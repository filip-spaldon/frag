//! Rendering. Styles and text formats come from `theme` (ANSI palette only, `NO_COLOR` aware).

use super::crew_input::{self, Input};
use super::app::*;
use super::mouse::{self, Target};
use super::selection::{self, Document, Region};
use super::theme::{self, accent, bold, key, line, plain};
use crate::cli::{self, home_rel, truncate};
use crate::config::{AccessRole, KeyAction, Paths};
use crate::launch::PLACEHOLDER_TITLE;
use crate::live::{Live, State};
use crate::model::{AgentKind, ItemKind, now_ms};
use crate::store::{SearchHit, SegmentRow, SessionRow, SharedSessionCacheRow};
use crate::settings;
use crate::usage::{AgentUsage, LiveQuota};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Cell, Clear, Padding, Paragraph, Row, Table};
use std::collections::HashMap;

/// Below this height the screen drops its spacing: no gap under the tabs, panes without a
/// bottom border, no rule under column names, so a terminal docked as a strip still lists rows.
const COMPACT_H: u16 = 16;

fn compact(area: Rect) -> bool {
    area.height < COMPACT_H
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let enabled = app.ctx.cfg.frag.mouse && app.busy.is_none();
    mouse::begin(enabled);
    super::selection::begin(enabled, app.mouse.selection.offset);
    draw_screen(f, app);
    if let Some(message) = app.mouse.clipboard.status() && !f.area().is_empty() {
        let area = Rect { y: f.area().bottom() - 1, height: 1, ..f.area() };
        f.render_widget(Clear, area);
        f.render_widget(Paragraph::new(message).style(theme::bold()), area);
        mouse::hit(area, Target::Status);
    }
    app.finish_mouse(f.area());
    app.mouse.selection.paint(f);
}

fn draw_screen(f: &mut Frame, app: &mut App) {
    if let Screen::Console(console) = &app.screen {
        super::console::draw(f, console, app.msg.as_ref().map(|msg| msg.text.as_str()), app.dialog.is_none());
        if let Some(dialog) = &app.dialog { draw_dialog(f, dialog, app); }
        return;
    }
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

// ---------- building blocks ----------

/// A rounded pane with its title on the top border.
pub(super) fn pane(title: &str, focus: bool) -> Block<'static> {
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

pub(super) fn edge_spans(spans: Vec<Span<'static>>) -> Line<'static> {
    let mut v = vec![Span::raw(" ")];
    v.extend(spans);
    v.push(Span::styled(" ─", line()));
    Line::from(v).right_aligned()
}

pub(super) fn crew_pane(mut title: Line<'static>, border: Style) -> Block<'static> {
    if let Some(edge) = title.spans.first_mut().filter(|span| span.content == "─") { edge.style = border; }
    Block::bordered().border_type(BorderType::Rounded).border_style(border)
        // Titles and notes are text, not part of the line.
        .title_style(Style::new().fg(Color::Reset)).padding(Padding::horizontal(1)).title(title)
}

/// Key hints: the key highlighted, then what it does.
fn hints(pairs: &[(&str, &str)]) -> Vec<Span<'static>> {
    hints_gap(pairs, 3)
}

/// Key hints that fit `w` columns. Each has a rank, 0 = always shown: a long line first gets
/// narrower gaps, then loses its highest ranks, the rightmost first.
pub(super) fn fit_hints(items: &[(&str, &str, u8)], w: usize) -> Vec<Span<'static>> {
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

/// Brand, workspace pills (when configured), view tabs and filter; drops less important items on narrow widths.
fn draw_tabs(f: &mut Frame, area: Rect, app: &App) {
    let w = area.width as usize;
    let has_ws = !app.ctx.cfg.workspaces.remote.is_empty();
    let needs_you = app.crew_states.values().filter(|state| state.rank == 0).count();
    let head = |full: bool, all_ws: bool, all_tabs: bool| {
        let mut v = vec![Span::styled(if full { "◆ frag" } else { "◆" }, theme::brand()), Span::raw(if full { "  " } else { " " })];
        if has_ws {
            let mut ws_count = 0usize;
            for ws in app.workspace_names() {
                let on = ws == app.workspace;
                if !on && !all_ws {
                    continue;
                }
                if ws_count > 0 {
                    v.push(Span::raw(" "));
                }
                let label = if ws == "personal" { "Personal".to_string() } else { ws };
                let pill = format!("[{label}]");
                v.push(if on { Span::styled(pill, theme::pill()) } else { Span::styled(pill, theme::dim()) });
                ws_count += 1;
            }
            v.push(Span::raw("  "));
        }
        let mut tab_count = 0usize;
        for (i, view) in View::ALL.into_iter().enumerate() {
            if view != app.view && !all_tabs {
                continue;
            }
            if tab_count > 0 {
                v.push(Span::raw(" "));
            }
            let label = format!(" {} {} ", view.title(), app.counts[i]);
            v.push(if view == app.view { Span::styled(label, theme::pill()) } else { Span::raw(label) });
            tab_count += 1;
        }
        if needs_you > 0 {
            v.push(Span::styled(format!("  ! {needs_you} in bg needs you"), theme::warn()));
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
    let tries = if has_ws {
        vec![
            (head(true, true, true), right(true, Some(&filter), 4)),
            (head(true, true, true), right(false, Some(&filter), 4)),
            (head(true, true, true), right(false, Some(&filter), 2)),
            (head(false, true, true), right(false, Some(&filter), 2)),
            (head(false, true, false), right(false, Some(&filter), 2)),
            (head(false, true, false), right(false, None, 0)),
            (head(true, false, true), right(false, Some(&filter), 2)),
            (head(false, false, true), right(false, Some(&filter), 2)),
            (head(false, false, false), right(false, Some(&filter), 2)),
            (head(false, false, false), right(false, None, 0)),
        ]
    } else {
        vec![
            (head(true, true, true), right(true, Some(&filter), 4)),
            (head(true, true, true), right(false, Some(&filter), 4)),
            (head(true, true, true), right(false, Some(&filter), 2)),
            (head(false, true, true), right(false, Some(&filter), 2)),
            (head(false, false, false), right(false, Some(&filter), 2)),
            (head(false, false, false), right(false, None, 0)),
        ]
    };
    let fit = tries.iter().position(|(l, r)| width(l) + width(r) + 2 <= w).unwrap_or(tries.len() - 1);
    let (l, r) = tries.into_iter().nth(fit).unwrap();
    let mut x = 0;
    for span in &l {
        if let Some(view) = View::ALL.into_iter().find(|v| span.content.starts_with(&format!(" {} ", v.title()))) {
            mouse::hit(mouse::part(area, x, span.width()), Target::View(view));
        }
        x += span.width();
    }
    if x + width(&r) + 2 <= w { mouse::hit(mouse::part(area, w.saturating_sub(6), 6), Target::Help); }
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
    } else if let Screen::Detail(d) = &app.screen {
        if d.remote_snap.is_some() {
            Line::from(fit_hints(
                &[
                    ("↑↓", "Scroll", 1),
                    ("PgUp PgDn", "Page", 3),
                    ("g G", "Start/End", 4),
                    ("f", "Fork private", 0),
                    ("o", "Tool outputs", 2),
                    ("esc", "Back", 0),
                ],
                w,
            ))
        } else if d.read_only_banner.is_some() {
            Line::from(fit_hints(
                &[
                    ("↑↓", "Scroll", 1),
                    ("PgUp PgDn", "Page", 3),
                    ("g G", "Start/End", 4),
                    ("o", "Tool outputs", 2),
                    ("e", "Rename", 3),
                    ("esc", "Back", 0),
                ],
                w,
            ))
        } else {
            Line::from(fit_hints(
                &[
                    ("↑↓", "Scroll", 1),
                    ("PgUp PgDn", "Page", 3),
                    ("g G", "Start/End", 4),
                    ("o", "Tool outputs", 2),
                    ("enter", "Continue", 0),
                    ("e", "Rename", 3),
                    ("esc", "Back", 0),
                ],
                w,
            ))
        }
    } else {
        let k = &app.ctx.cfg.keys;
        let status = match app.view {
            View::Active => (k.get(KeyAction::Archive), "Archive"),
            View::Archived => (k.get(KeyAction::Reopen), "Reopen"),
            View::Hidden => (k.get(KeyAction::Reopen), "Show again"),
            View::Trashed => (k.get(KeyAction::Reopen), "Restore"),
        };
        let mut items = vec![
            ("enter", if app.selected_opens_crew() { "Open" } else { "Continue" }, 0u8),
            (k.get(KeyAction::New), "New crew", 1),
        ];
        if !app.ctx.cfg.workspaces.remote.is_empty() {
            items.push((k.get(KeyAction::Workspace), "Workspace", 2));
        }
        if app.selected_has_secret_blocked() {
            items.push((k.get(KeyAction::Share), "Recover", 1));
        } else if app.selected_can_share() {
            items.push((k.get(KeyAction::Share), "Share", 3));
        }
        if app.workspace != "personal" {
            items.push((k.get(KeyAction::Refresh), "Sync", 3));
        }
        items.extend([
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
        ]);
        if app.selected().is_some_and(|s| app.crew_states.contains_key(&s.id)) {
            items.insert(1, (k.get(KeyAction::Stop), "Stop", 1));
        }
        Line::from(fit_hints(&items, w))
    };
    if app.msg.is_none() && app.busy.is_none() { mouse::hints(area, &l); }
    f.render_widget(Paragraph::new(l), area);
}

// ---------- session list ----------

/// `[open]` for a session open in a frag window (crews show their state in the State column).
fn session_badge(app: &App, sid: &str) -> Option<(&'static str, Style)> {
    app.active_sessions.contains(sid).then_some((" [open]", accent()))
}

fn table_selection(app: &App, count: usize, state: &mut ratatui::widgets::TableState) {
    if let Some((Region::Preview, top)) = app.mouse.selection.offset && app.dialog.is_none() {
        // Keep the keyboard selection unchanged while the pointer scrolls past it.
        state.select(None);
        *state.offset_mut() = top.min(count.saturating_sub(1));
    } else {
        state.select((count > 0).then_some(app.sel));
    }
}

fn draw_list(f: &mut Frame, area: Rect, app: &App, table_state: &mut ratatui::widgets::TableState) {
    if app.workspace != "personal" {
        draw_workspace_list(f, area, app, table_state);
        return;
    }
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
    let mut cols: Vec<SortCol> = [SortCol::Hidden, SortCol::State, SortCol::Folder, SortCol::Prompts, SortCol::Size, SortCol::LastActive]
        .into_iter()
        .filter(|c| *c != SortCol::Hidden || hidden)
        .collect();
    // A crew label such as "⏸ 12/12 rate limit 14:05" is longer than "native".
    let state_w = app.crew_states.values().map(|s| s.label.chars().count()).max().unwrap_or(0).clamp(20, 26);
    let fixed = |c: SortCol| match c {
        SortCol::Hidden => 16,
        SortCol::State => state_w,
        SortCol::Prompts => 7,
        SortCol::Size => 8,
        SortCol::LastActive => 13,
        _ => 0,
    };
    let layout = |cols: &[SortCol]| {
        let rest = w.saturating_sub(cols.iter().map(|c| fixed(*c) + 2).sum());
        let folder_w = if cols.contains(&SortCol::Folder) {
            (rest * 65 / 100).min(48).min(rest.saturating_sub(min_title))
        } else {
            0
        };
        (rest - folder_w, folder_w)
    };
    for drop in [SortCol::Size, SortCol::Prompts, SortCol::Folder, SortCol::Hidden, SortCol::LastActive] {
        if drop == app.sort.col && (drop != SortCol::LastActive || w >= 58) {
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
    let mut titles = Document::default();
    let rows: Vec<Row> = app
        .sessions
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let on = i == app.sel;
            let placeholder = s.title == "untitled" || s.title == PLACEHOLDER_TITLE;
            let title_spans = vec![
                if on { Span::styled("▌ ", accent()) } else { Span::raw("  ") },
                Span::styled(truncate(&s.title, session_w.saturating_sub(2)), if placeholder { theme::italic() } else { plain() }),
            ];
            titles.push(2, &title_spans[1].content, false);
            let mut cells = vec![Cell::from(Line::from(title_spans))];
            for c in &cols {
                cells.push(match c {
                    SortCol::Hidden => {
                        let reason = theme::hidden_label(s.hidden.as_deref().unwrap_or("")).to_string();
                        Cell::from(Span::styled(reason, theme::warn()))
                    }
                    SortCol::State => {
                        let spans = if let Some(state) = app.crew_states.get(&s.id) {
                            vec![Span::styled(state.label.clone(), state.style())]
                        } else {
                            let mut native = vec![Span::styled("native", theme::dim())];
                            if let Some((badge, style)) = session_badge(app, &s.id) {
                                native.push(Span::styled(badge, style));
                            }
                            native
                        };
                        Cell::from(Line::from(spans))
                    }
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
    table_selection(app, app.sessions.len(), table_state);
    f.render_stateful_widget(table, inner, table_state);
    if inner.height > 1 && !tight {
        f.render_widget(Paragraph::new(Span::styled("─".repeat(w), line())), Rect { y: inner.y + 1, height: 1, ..inner });
    }

    let n = app.sessions.len();
    let visible = (inner.height as usize).saturating_sub(if tight { 1 } else { 2 });
    let first = table_state.offset();
    mouse::hit(inner, Target::Wheel);
    for (i, session) in app.sessions.iter().enumerate().skip(first).take(visible) {
        mouse::hit(mouse::row(inner, usize::from(inner.height) - visible + i - first), Target::Row(i, session.id.clone()));
    }
    selection::register(Region::Preview, Rect { y: inner.bottom() - visible as u16,
        height: visible as u16, width: session_w as u16, ..inner }, first, titles.into());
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
        l.extend(hints(&[("n", "New crew"), ("tab", "Other views"), ("f", "Filter")]));
        f.render_widget(Paragraph::new(Line::from(l)), Rect { y, height: 1, ..inner });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WsCol {
    Hidden,
    Mode,
    Lock,
    Agent,
    LastActive,
}

impl WsCol {
    fn title(self) -> &'static str {
        match self {
            WsCol::Hidden => "Hidden because",
            WsCol::Mode => "MODE",
            WsCol::Lock => "LOCK",
            WsCol::Agent => "AGENT",
            WsCol::LastActive => "LAST ACTIVE",
        }
    }
    fn width(self) -> usize {
        match self {
            WsCol::Hidden => 16,
            WsCol::Mode => 8,
            WsCol::Lock => 14,
            WsCol::Agent => 12,
            WsCol::LastActive => 13,
        }
    }
    fn sort_col(self) -> Option<SortCol> {
        match self {
            WsCol::Hidden => Some(SortCol::Hidden),
            WsCol::Agent => Some(SortCol::Agent),
            WsCol::LastActive => Some(SortCol::LastActive),
            WsCol::Mode | WsCol::Lock => None,
        }
    }
}

fn draw_workspace_list(f: &mut Frame, area: Rect, app: &App, table_state: &mut ratatui::widgets::TableState) {
    let hidden = app.view == View::Hidden;
    let tight = compact(f.area());
    let title = if hidden {
        format!("{} · Hidden sessions", app.workspace)
    } else {
        format!("{} · Sessions", app.workspace)
    };
    let block = pane(&title, false);
    let block = if tight { block.borders(ratatui::widgets::Borders::TOP) } else { block };
    let inner = block.inner(area);
    let w = inner.width as usize;

    let min_title = 18usize;
    let mut cols: Vec<WsCol> = [WsCol::Hidden, WsCol::Mode, WsCol::Lock, WsCol::Agent, WsCol::LastActive]
        .into_iter()
        .filter(|c| *c != WsCol::Hidden || hidden)
        .collect();
    let session_w_for = |cols: &[WsCol]| w.saturating_sub(cols.iter().map(|c| c.width() + 2).sum());
    for drop in [WsCol::Hidden, WsCol::Lock, WsCol::Agent, WsCol::Mode, WsCol::LastActive] {
        if drop.sort_col() == Some(app.sort.col) {
            continue;
        }
        if session_w_for(&cols) >= min_title {
            break;
        }
        cols.retain(|c| *c != drop);
    }
    let session_w = session_w_for(&cols);
    let mut widths = vec![session_w];
    widths.extend(cols.iter().map(|c| c.width()));

    let col_title = |name: &str, sort_target: Option<SortCol>| {
        let arrow = match (sort_target == Some(app.sort.col), app.sort.desc) {
            (false, _) => " ",
            (true, true) => "▼",
            (true, false) => "▲",
        };
        Cell::from(Line::from(vec![Span::raw(name.to_string()), Span::raw(" "), Span::styled(arrow, accent())]))
    };
    let mut head = vec![col_title("  SESSION", Some(SortCol::Session))];
    head.extend(cols.iter().map(|c| col_title(c.title(), c.sort_col())));
    let header = Row::new(head).style(bold()).bottom_margin(u16::from(!tight));

    let now = now_ms();
    let mut titles = Document::default();
    let rows: Vec<Row> = app
        .list_rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let on = i == app.sel;
            let (title_cell, cells_tail) = match row {
                ListRow::Local { session: s, locked_by, lock_expires_at } => {
                    let placeholder = s.title == "untitled" || s.title == PLACEHOLDER_TITLE;
                    let badge = match s.sync_status.as_str() {
                        "secret_blocked" => Some((" [secret blocked]", theme::err())),
                        "conflict" => Some((" [conflict]", theme::warn())),
                        _ => session_badge(app, &s.id),
                    };
                    let badge_w = badge.map_or(0, |(b, _)| b.chars().count());
                    let title_room = session_w.saturating_sub(2 + badge_w);
                    let mut spans = vec![
                        if on { Span::styled("▌ ", accent()) } else { Span::raw("  ") },
                        Span::styled(truncate(&s.title, title_room), if placeholder { theme::italic() } else { plain() }),
                    ];
                    if let Some((b, st)) = badge {
                        spans.push(Span::styled(b, st));
                    }
                    let tail: Vec<Cell> = cols
                        .iter()
                        .map(|c| match c {
                            WsCol::Hidden => Cell::from(Span::styled(
                                theme::hidden_label(s.hidden.as_deref().unwrap_or("")).to_string(),
                                theme::warn(),
                            )),
                            WsCol::Mode => match s.share_mode.as_str() {
                                "rw" => Cell::from(Span::styled("rw", theme::ok())),
                                "ro" => Cell::from(Span::styled("ro", accent())),
                                _ => Cell::from(Span::styled("priv", theme::dim())),
                            },
                            WsCol::Lock => {
                                if let Some(actor) = active_lock_actor(locked_by.as_deref(), *lock_expires_at, now) {
                                    Cell::from(Span::styled(truncate(&format!("@{actor}"), 13), theme::warn()))
                                } else {
                                    Cell::from(Span::styled("—", theme::dim()))
                                }
                            }
                            WsCol::Agent => Cell::from(Line::from(theme::agent_codes(&s.chain))),
                            WsCol::LastActive => Cell::from(theme::last_active(s.last_activity_at.or(Some(s.updated_at)), now)),
                        })
                        .collect();
                    titles.push(2, &spans[1].content, false);
                    (Cell::from(Line::from(spans)), tail)
                }
                ListRow::Remote(snap) => {
                    let spans = vec![
                        if on { Span::styled("▌ ", accent()) } else { Span::raw("  ") },
                        Span::styled(truncate(&if snap.is_crew() { format!("[remote crew] {}", snap.title) }
                            else { snap.title.clone() }, session_w.saturating_sub(2)), plain()),
                    ];
                    let author = if snap.shared_by.trim().is_empty() { "member" } else { snap.shared_by.trim() };
                    let tail: Vec<Cell> = cols
                        .iter()
                        .map(|c| match c {
                            WsCol::Hidden => Cell::from(""),
                            WsCol::Mode => {
                                let (m_label, m_style) = if snap.access_mode == "rw" {
                                    ("rw", theme::ok())
                                } else {
                                    ("ro", accent())
                                };
                                Cell::from(Line::from(vec![
                                    Span::styled(m_label, m_style),
                                    Span::styled("·srv", theme::dim()),
                                ]))
                            }
                            WsCol::Lock => {
                                if let Some(actor) = active_lock_actor(snap.locked_by.as_deref(), snap.lock_expires_at, now) {
                                    Cell::from(Span::styled(truncate(&format!("@{actor}"), 13), theme::warn()))
                                } else {
                                    Cell::from(Span::styled("—", theme::dim()))
                                }
                            }
                            WsCol::Agent => Cell::from(Span::styled(truncate(&format!("@{author}"), 11), theme::dim())),
                            WsCol::LastActive => Cell::from(theme::last_active(Some(snap.updated_at), now)),
                        })
                        .collect();
                    titles.push(2, &spans[1].content, false);
                    (Cell::from(Line::from(spans)), tail)
                }
            };
            let mut all_cells = Vec::with_capacity(1 + cells_tail.len());
            all_cells.push(title_cell);
            all_cells.extend(cells_tail);
            let r = Row::new(all_cells);
            if on { r.style(theme::selected()) } else { r }
        })
        .collect();

    let table = Table::new(rows, widths.into_iter().map(|c| Constraint::Length(c as u16))).header(header).column_spacing(2);
    table_selection(app, app.list_rows.len(), table_state);
    f.render_stateful_widget(table, inner, table_state);
    if inner.height > 1 && !tight {
        f.render_widget(Paragraph::new(Span::styled("─".repeat(w), line())), Rect { y: inner.y + 1, height: 1, ..inner });
    }

    let n = app.list_rows.len();
    let visible = (inner.height as usize).saturating_sub(if tight { 1 } else { 2 });
    let first = table_state.offset();
    mouse::hit(inner, Target::Wheel);
    for (i, row) in app.list_rows.iter().enumerate().skip(first).take(visible) {
        let id = match row { ListRow::Local { session, .. } => &session.id, ListRow::Remote(s) => &s.id };
        mouse::hit(mouse::row(inner, usize::from(inner.height) - visible + i - first), Target::Row(i, id.clone()));
    }
    selection::register(Region::Preview, Rect { y: inner.bottom() - visible as u16,
        height: visible as u16, width: session_w as u16, ..inner }, first, titles.into());
    let range = format!("{}–{} of {n}", first + 1, (first + visible).min(n));
    let block = match (n > 0 && visible > 0, tight) {
        (false, _) => block,
        (true, false) => block.title_bottom(edge(range)),
        (true, true) => block.title(edge(range).right_aligned()),
    };
    f.render_widget(block, area);
    if n == 0 && inner.height > 0 {
        let y = inner.y + 3.min(inner.height - 1);
        let mut l = vec![Span::raw("No sessions in this workspace.   ")];
        l.extend(hints(&[("R", "Sync"), ("w", "Workspace"), ("tab", "Other views")]));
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
    let scope = if app.workspace == "personal" {
        view.to_string()
    } else {
        format!("{} · {view}", app.workspace)
    };
    let block = pane(&format!("Search in {scope}"), true);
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
    let status_width = Line::raw(&status).width();
    let input_width = usize::from(inner.width);
    let room = if input_width >= status_width + 12 { input_width - status_width - 2 } else { input_width };
    let (query, cursor) = s.query.line(Line::styled("/ ", key()), room, plain(), app.dialog.is_none());
    if let Some(cursor) = cursor { s.query.mouse_line(mouse::part(inner, 0, room), cursor); }
    f.render_widget(Paragraph::new(query), inner);
    if room < input_width && inner.height > 0 {
        f.buffer_mut().set_string(inner.right() - status_width as u16, inner.y, status, plain());
    }
    crew_input::place_cursor(f, inner, cursor, 0);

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
    let mut rows = Vec::new();
    let mut snippets = Document::default();
    for (i, h) in s.hits.iter().enumerate() {
        let first = lines.len();
        if prev != Some(h.session_id.as_str()) {
            if prev.is_some() {
                lines.push(Line::raw(""));
            }
            if i == s.sel {
                // Show the group header with its first hit.
                sel_top = lines.len();
            }
            lines.extend(group_head(
                h,
                s.sessions.get(&h.session_id),
                s.remote_snaps.get(&h.session_id),
                counts[h.session_id.as_str()],
                &paths,
                w,
                now,
            ));
            prev = Some(&h.session_id);
        } else if i == s.sel {
            sel_top = lines.len();
        }
        if i == s.sel {
            sel_line = lines.len();
        }
        for _ in first..lines.len() { snippets.skip(); }
        let line = hit_line(h, i == s.sel, w, now);
        let x = line.spans.iter().take(3).map(Span::width).sum::<usize>();
        let text: String = line.spans.iter().skip(3).map(|s| s.content.as_ref()).collect();
        snippets.push(x as isize, text.trim_end(), false);
        lines.push(line);
        rows.extend((first..lines.len()).map(|y| (y, i)));
    }
    let h = (body.height as usize).max(1);
    if sel_top < *scroll {
        *scroll = sel_top;
    }
    if sel_line >= *scroll + h {
        *scroll = sel_line + 1 - h;
    }
    *scroll = selection::offset(Region::Preview, *scroll, lines.len().saturating_sub(h));
    mouse::hit(list, Target::Wheel);
    selection::register(Region::Preview, body, *scroll, snippets.into());
    for (y, i) in rows.into_iter().skip(*scroll).take(h) {
        mouse::hit(mouse::row(body, y - *scroll), Target::Row(i, s.hits[i].session_id.clone()));
    }
    f.render_widget(Paragraph::new(lines).scroll((*scroll as u16, 0)), body);
    let block = match (s.hits.is_empty(), tight) {
        (true, _) => block,
        (false, false) => block.title_bottom(edge(format!("match {} of {}", s.sel + 1, s.hits.len()))),
        (false, true) => block.title(edge(format!("match {} of {}", s.sel + 1, s.hits.len())).right_aligned()),
    };
    f.render_widget(block, list);
}

/// Session title, and on the right its agents, folder (or `[remote]` author), number of
/// matches and last activity; on two lines when they do not fit one.
fn group_head(
    h: &SearchHit,
    s: Option<&SessionRow>,
    r: Option<&SharedSessionCacheRow>,
    n: usize,
    paths: &Paths,
    w: usize,
    now: i64,
) -> Vec<Line<'static>> {
    let mut right = Vec::new();
    if let Some(r) = r {
        let author = if r.shared_by.trim().is_empty() { "member" } else { r.shared_by.trim() };
        right.push(Span::styled(if r.is_crew() { "[remote crew]" } else { "[remote]" }, accent().add_modifier(Modifier::BOLD)));
        right.push(Span::raw(format!(" {} · @{author} · ", r.access_mode)));
    } else if let Some(s) = s {
        right.extend(theme::agents(&s.chain));
        right.push(Span::raw(format!(" · {} · ", home_rel(paths, &s.cwd))));
    }
    right.push(Span::raw(plural(n, "match", "matches")));
    if let Some(t) = s.and_then(|s| s.last_activity_at).or_else(|| r.map(|r| r.updated_at)) {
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
    mouse::hit(body, Target::Wheel);
    let (conv, block, tight) = draw_detail_chrome(f, top, body, app, d);
    let inner = block.inner(conv);
    let Screen::Detail(d) = &mut app.screen else { return };
    d.view_h = inner.height as usize;
    d.ensure_lines(inner.width as usize);
    d.scroll = d.scroll.min(d.lines.len().saturating_sub(d.view_h));
    selection::register(Region::Detail, inner, d.scroll, d.document.clone());
    draw_detail_conv(f, conv, block, tight, &d.lines, d.scroll, d.view_h);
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

    let body = if let Some(banner) = &d.read_only_banner {
        let [ban_area, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(body);
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("  ⚠ ", theme::warn().add_modifier(Modifier::BOLD)),
                Span::styled(truncate(banner, (ban_area.width as usize).saturating_sub(4)), theme::warn().add_modifier(Modifier::BOLD)),
            ])),
            ban_area,
        );
        rest
    } else {
        body
    };

    // Overview and segments give way to the conversation on short terminals.
    let has_segs = d.remote_snap.is_none() && !d.segs.is_empty();
    let seg_h = if has_segs {
        (d.segs.len().min(6) + 3 + usize::from(d.segs.len() > 6)) as u16
    } else {
        0
    };
    // Narrow: one label and value per line instead of two side by side.
    let one_col = body.width < 72;
    let over_h: u16 = if one_col { 10 } else { 6 };
    let (show_over, show_segs) = (body.height >= over_h + seg_h + 6, has_segs && body.height >= seg_h + 6);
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
        let pairs = if let Some(snap) = &d.remote_snap {
            let author = if snap.shared_by.trim().is_empty() { "member" } else { snap.shared_by.trim() };
            let lock = active_lock_actor(snap.locked_by.as_deref(), snap.lock_expires_at, now)
                .map(|a| format!("@{a}"))
                .unwrap_or_else(|| "unlocked".into());
            let ws_val = format!("ws:{} · {} · v{}", snap.workspace, snap.access_mode, snap.version);
            [
                (("Author", v(format!("@{author}"))), ("Workspace", v(ws_val))),
                (("Lock", v(lock)), ("Last active", v(theme::last_active(Some(snap.updated_at), now)))),
                (("Prompts", v(s.turns.to_string())), ("Mode", v(snap.access_mode.clone()))),
                (("Dialog size", v(theme::tokens(total))), ("Tools", v(if snap.tools_included { "included" } else { "omitted" }.into()))),
            ]
        } else {
            let mut status = v(s.status.clone());
            if let Some(h) = &s.hidden {
                status.push(Span::raw(" · hidden: "));
                status.push(Span::styled(theme::hidden_label(h).to_string(), theme::warn()));
            }
            let crew = app.crew_states.contains_key(&s.id);
            let agents = if crew {
                v(super::crew_state::roles_label(&app.ctx.store.conn, &s.id).unwrap_or_default())
            } else {
                theme::agents(&s.chain).into_iter().map(|sp| sp.patch_style(bold())).collect()
            };
            let mut size = v(theme::tokens(total));
            size.push(Span::raw(format!("  (text {} · tool markers {})", k(dialog), k(markers))));
            [
                ((if crew { "Roles" } else { "Agent" }, agents), ("Folder", v(home_rel(&paths, &s.cwd)))),
                (("Status", status), ("Last active", v(theme::last_active(s.last_activity_at.or(Some(s.updated_at)), now)))),
                (("Prompts", v(s.turns.to_string())), ("Started", v(theme::date_time(started)))),
                (("Dialog size", size), ("Tool I/O", v(theme::tokens(io)))),
            ]
        };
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
                ("native", _) if g.import_bytes > 0 => "workspace import".into(),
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
        Tone::Side => theme::side(),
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

/// A form choice.
fn field(label: &str, value: String, active: bool) -> Line<'static> {
    let mut spans = field_head(label, active);
    spans.push(Span::styled(format!(" ‹ {value} › "), if active { theme::selected() } else { plain() }));
    Line::from(spans)
}

fn input_field(label: &str, value: &Input, active: bool, width: usize, style: Style) -> (Line<'static>, Option<usize>) {
    let mut prefix = field_head(label, active);
    prefix.push(Span::raw(" "));
    value.layout_line(Line::from(prefix), width, if active { theme::selected().patch(style) } else { style }, active)
}

fn folder_field(value: &Input, state: FolderState, active: bool, width: usize) -> (Line<'static>, Option<usize>) {
    let (color, note) = match state {
        FolderState::Exists => (theme::ok(), "✓"),
        FolderState::Missing => (theme::err(), "✗ does not exist"),
        FolderState::NotDir => (theme::err(), "✗ not a folder"),
        FolderState::Empty => (theme::err(), "✗ enter a folder"),
    };
    let (mut line, cursor) = input_field("Folder", value, active, width.saturating_sub(Line::raw(note).width() + 1), color);
    line.spans.push(Span::styled(format!(" {note}"), color));
    (line, cursor)
}

fn hint_line(pairs: &[(&str, &str)]) -> Line<'static> {
    Line::from(hints(pairs))
}

fn pick_header(stage: &PickStage) -> Line<'static> {
    Line::styled(match stage {
        PickStage::Segment => "Which segment to move?",
        PickStage::Target => "Attach to which session?",
    }, bold())
}

fn pick_footer() -> Line<'static> {
    hint_line(&[("↑↓", "Move"), ("enter", "Select"), ("esc", "Cancel")])
}

fn pick_rows(p: &PickForm, area: Rect) -> std::ops::Range<usize> {
    let width = usize::from(area.width.min(90).saturating_sub(6)).max(1);
    let reserved = 2 + wrap_line(&pick_header(&p.stage), width).len() + wrap_line(&pick_footer(), width).len();
    let count = usize::from(area.height).saturating_sub(reserved).clamp(1, 11);
    let (selected, len) = match p.stage {
        PickStage::Segment => (p.seg_sel, p.segs.len()),
        PickStage::Target => (p.sel, p.targets.len()),
    };
    let start = (selected + 1).saturating_sub(count);
    start..(start + count).min(len)
}

fn draw_dialog(f: &mut Frame, d: &Dialog, app: &App) {
    mouse::modal();
    let area = f.area();
    let mut cursor = None;
    let (title, danger, lines, w, h): (&str, bool, Vec<Line>, u16, u16) = match d {
        Dialog::Settings(st) => return draw_settings(f, st, app, area),
        Dialog::Publish(p) => return draw_publish(f, p, area),
        Dialog::Usage(u) => return draw_usage(f, u, app, area),
        Dialog::Help if matches!(app.screen, Screen::Console(_)) => {
            let keys = [
                ("Shift + drag", "Terminal selection if supported"),
                ("Esc", "Clear selection, close or go back"), ("Tab", "Switch input and panel"),
                ("↑↓ / PgUp / PgDn", "Read the card or scroll the panel"),
                ("Ctrl+O", "Expand or fold all Chat steps"),
                ("←→ then Enter", "Choose and confirm an approval"),
                ("Drag to copy", "Double/triple click for word/line"),
                ("F2", "Toggle picker details"),
                ("r", "Retry an unavailable catalog"),
                ("F4", "Switch answer and command input"),
                ("F1 / ? (in panel)", "Show these keys"),
                ("p / /pause", "Pause a running crew"),
                ("/resume [text]", "Resume or message Coordinator"),
            ];
            let mut lines: Vec<_> = keys.iter().map(|(key_name, label)| Line::from(vec![
                Span::styled(format!("{key_name:<19}"), key()), Span::raw(*label),
            ])).collect();
            let mut width = 74;
            if area.height < 13 && area.width >= 130 {
                let right = lines.split_off(lines.len().div_ceil(2));
                for (line, other) in lines.iter_mut().zip(right) {
                    line.spans.push(Span::raw(" ".repeat(64 - line.width())));
                    line.spans.extend(other.spans);
                }
                width = 130;
            }
            let height = lines.len() as u16 + 3;
            ("Crew keys", false, lines, width, height)
        }
        Dialog::Help => {
            let k = &app.ctx.cfg.keys;
            let sort_pair = format!("{}  {}", k.get(KeyAction::Sort), k.get(KeyAction::SortDir));
            let ar_pair = format!("{}  {}", k.get(KeyAction::Archive), k.get(KeyAction::Reopen));
            let quit_pair = format!("{}  esc", k.get(KeyAction::Quit));
            let view_pair = if k.get(KeyAction::View) == "tab" { "tab  A".into() } else { k.get(KeyAction::View).to_string() };
            let keys: Vec<(String, &'static str)> = vec![
                ("Drag".into(), "Copy on release. Double-click a word, triple-click a line"),
                ("Shift+drag".into(), "Terminal selection if supported. Esc clears frag selection"),
                ("↑↓  j k".into(), "Move"),
                ("g  G".into(), "Top / bottom"),
                ("enter".into(), "Open a crew, or continue an old session as one"),
                (k.get(KeyAction::Stop).into(), "On a crew: stop it"),
                (k.get(KeyAction::New).into(), "New crew"),
                (k.get(KeyAction::Rename).into(), "Rename session"),
                (k.get(KeyAction::Search).into(), "Search, live: enter continues, tab shows details"),
                (k.get(KeyAction::Filter).into(), "Filter: all / agent / this folder"),
                (sort_pair, "Sort by the next column / reverse the order"),
                (k.get(KeyAction::Usage).into(), "Usage & live quotas for every agent"),
                (k.get(KeyAction::Workspace).into(), "Switch active workspace (process-local)"),
                (k.get(KeyAction::Share).into(), "Share private session / recover secret-blocked sync"),
                (k.get(KeyAction::Settings).into(), "Settings: instructions, skills, subagents, memory, workspaces, MCP, keys"),
                (view_pair, "Views: Active / Archived / Hidden / Trash"),
                (k.get(KeyAction::Details).into(), "Details (o shows tool outputs)"),
                (ar_pair, "Archive / reopen (reopen also restores trashed files"),
                (String::new(), "and shows a hidden session again)"),
                (k.get(KeyAction::Delete).into(), "Delete: move to the trash, optionally the native files"),
                (k.get(KeyAction::Pick).into(), "Attach a segment to another session"),
                (k.get(KeyAction::Refresh).into(), "Re-index / sync active remote workspace"),
                (quit_pair, "Quit / back, close"),
            ];
            let n = keys.len() as u16;
            let lines = keys
                .into_iter()
                .map(|(k, what)| Line::from(vec![Span::styled(format!("{k:<12}"), key()), Span::raw(what)]))
                .collect();
            ("Keys", false, lines, 78, n + 3)
        }
        Dialog::CrewNew(form) => return super::crew_new::draw(f, form, &app.ctx, &app.live),
        Dialog::PullRemote(p) => {
            let state = folder_state(&app.ctx.paths.home, &p.cwd);
            let iw = (76u16.min(area.width) as usize).saturating_sub(6);
            let (field_line, column) = folder_field(&p.cwd, state, p.field == 1 && !p.create, iw);
            cursor = column.map(|column| (3, column));
            let author = if p.snap.shared_by.trim().is_empty() { "member" } else { p.snap.shared_by.trim() };
            let mut v = vec![
                Line::from(vec![
                    Span::styled(truncate(&p.snap.title, iw.saturating_sub(24)), bold()),
                    Span::styled(format!("  @{author} · v{} · {}", p.snap.version, p.snap.access_mode), theme::dim()),
                ]),
                Line::raw(""),
                field("Agent", p.agent.name().to_string(), p.field == 0),
                field_line,
                Line::raw(""),
            ];
            let action_lbl = if p.share_as_private { "Fork & Open" } else { "Pull & Open" };
            if p.create {
                let fp = folder_path(&app.ctx.paths.home, &p.cwd).map(|p| p.display().to_string()).unwrap_or_default();
                v.push(Line::styled(format!("Folder {} does not exist. Create it?", truncate_left(&fp, iw.saturating_sub(34).clamp(8, 50))), bold()));
                v.push(Line::from(fit_hints(&[("y enter", "Create and open", 0), ("n esc", "Back", 0)], iw)));
            } else {
                v.push(Line::from(fit_hints(&[("tab ↑↓", "Field", 1), ("←→", "Agent", 2), ("enter", action_lbl, 0), ("esc", "Cancel", 0)], iw)));
            }
            if let Some(e) = &p.error {
                v.push(Line::raw(""));
                v.push(Line::styled(truncate(e, iw), theme::err()));
            }
            let title = if p.share_as_private { "Fork shared session (private)" } else { "Pull shared session" };
            let h = v.len() as u16 + 3;
            (title, false, v, 76, h)
        }
        Dialog::Divergence(d) => {
            let iw = (80u16.min(area.width) as usize).saturating_sub(6);
            let mut v = vec![
                Line::styled(
                    format!(
                        "“{}” diverged (local v{} vs remote v{}):",
                        truncate(&d.title, iw.saturating_sub(42).max(12)),
                        d.local_version,
                        d.remote_version
                    ),
                    bold(),
                ),
                Line::raw(""),
                row_line(vec![Span::raw("Pull latest remote & archive local")], d.sel == 0, iw),
                row_line(vec![Span::raw("Keep local as private fork")], d.sel == 1, iw),
                Line::raw(""),
                Line::from(fit_hints(&[("↑↓", "Choose", 1), ("enter", "Confirm", 0), ("esc", "Cancel", 0)], iw)),
            ];
            if let Some(e) = &d.error {
                v.push(Line::raw(""));
                v.push(Line::styled(truncate(e, iw), theme::err()));
            }
            let h = v.len() as u16 + 3;
            ("Session diverged", true, v, 80, h)
        }
        Dialog::ShareSession(s) => {
            let iw = (78u16.min(area.width) as usize).saturating_sub(6);
            match &s.kind {
                ShareSessionMode::Recovery { sel, findings_summary } => {
                    let detail_line = match findings_summary {
                        Some(summary) => format!("Gate 1 detected: {summary}"),
                        None => "Blocked by server Gate 2 secret filter (no local Gate 1 hits).".to_string(),
                    };
                    let mut v = vec![
                        Line::styled(truncate(&s.title, iw), bold()),
                        Line::styled(
                            truncate(
                                &format!("Workspace {}: live upload paused (secret detected under strict policy).", s.workspace),
                                iw,
                            ),
                            theme::warn(),
                        ),
                        Line::styled(truncate(&detail_line, iw), theme::err()),
                        Line::raw(""),
                        row_line(vec![Span::raw("Enable redact-on-push & retry sync")], *sel == 0, iw),
                        row_line(vec![Span::raw("Downgrade session to private")], *sel == 1, iw),
                        Line::raw(""),
                        Line::from(fit_hints(&[("↑↓", "Choose", 1), ("enter", "Confirm", 0), ("esc", "Cancel", 0)], iw)),
                    ];
                    if let Some(e) = &s.error {
                        v.push(Line::raw(""));
                        v.push(Line::styled(truncate(e, iw), theme::err()));
                    }
                    let h = v.len() as u16 + 3;
                    ("Secret detected — sync paused", true, v, 78, h)
                }
                ShareSessionMode::Share { share_mode, redact, crew_diffs, field: active_field, scan, .. } => {
                    let danger = scan.error.is_some() || (!scan.clean && !*redact);
                    let ws_val = s.selected_workspace().to_string();
                    let mode_label = if crew_diffs.is_some() { "Crew snapshot (ro)" }
                        else if share_mode == "rw" { "Shared (rw)" } else { "Shared (ro)" };
                    let gate_line = if let Some(error) = &scan.error {
                        Line::from(vec![
                            Span::styled("✗ ", theme::err()),
                            Span::styled(truncate(&format!("Cannot share: {error}"), iw.saturating_sub(2)), theme::err()),
                        ])
                    } else if scan.clean {
                        let msg = if scan.stripped_count > 0 {
                            format!("Gate 1: clean ({} path/origin stripped)", scan.stripped_count)
                        } else {
                            "Gate 1: clean (no secrets detected)".to_string()
                        };
                        Line::from(vec![
                            Span::styled("✓ ", theme::ok()),
                            Span::styled(truncate(&msg, iw.saturating_sub(2)), theme::ok()),
                        ])
                    } else if *redact {
                        let detail = scan.findings_summary.as_deref().unwrap_or("secret detected");
                        let msg = format!("Gate 1: {} secret(s) will be REDACTED ({detail})", scan.redacted_count);
                        Line::from(vec![
                            Span::styled("! ", theme::warn()),
                            Span::styled(truncate(&msg, iw.saturating_sub(2)), theme::warn()),
                        ])
                    } else {
                        let detail = scan.findings_summary.as_deref().unwrap_or("secret detected");
                        let msg = format!("Gate 1 BLOCKED: {detail} (x toggles redact)");
                        Line::from(vec![
                            Span::styled("✗ ", theme::err()),
                            Span::styled(truncate(&msg, iw.saturating_sub(2)), theme::err()),
                        ])
                    };
                    let mut v = vec![
                        Line::from(vec![
                            Span::styled("  Session   ", theme::dim()),
                            Span::styled(truncate(&s.title, iw.saturating_sub(12)), bold()),
                        ]),
                        field("Workspace", ws_val, *active_field == 0),
                        field("Mode", mode_label.to_string(), *active_field == 1),
                        field("Redact", if *redact { "ON" } else { "OFF" }.to_string(), *active_field == 2),
                        gate_line,
                        Line::raw(""),
                        Line::from(fit_hints(
                            &[("tab ↑↓", "Field", 2), ("←→", "Change", 1), ("x", "Redact", 0), ("enter", "Share", 0), ("esc", "Cancel", 0)],
                            iw,
                        )),
                    ];
                    if let Some(e) = &s.error {
                        v.push(Line::raw(""));
                        v.push(Line::styled(truncate(e, iw), theme::err()));
                    }
                    if let Some(diffs) = crew_diffs {
                        v.insert(4, field("Diffs", if *diffs { "ON" } else { "OFF" }.to_owned(), *active_field == 3));
                    }
                    let h = v.len() as u16 + 3;
                    ("Share session to workspace", danger, v, 78, h)
                }
            }
        }
        Dialog::Rename(r) => {
            let iw = (76u16.min(area.width) as usize).saturating_sub(6);
            let (line, column) = input_field("Title", &r.title, true, iw, plain());
            cursor = column.map(|column| (0, column));
            let mut v = vec![
                line,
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
        Dialog::QuitRunning => {
            let crews = app.crew_host.running();
            let n = crews.len();
            let mut v = vec![Line::styled(format!("{} still running in this window:", plural(n, "crew is", "crews are")), bold())];
            let labels: Vec<String> = crews.iter().map(|sid| format!("crew {}", app.ctx.store.session(sid).map(|s| s.title).unwrap_or_else(|_| sid.clone()))).collect();
            for label in labels.iter().take(8) {
                v.push(Line::raw(format!("  • {}", truncate(label, 60))));
            }
            if n > 8 {
                v.push(Line::raw(format!("  … and {} more", n - 8)));
            }
            v.push(Line::raw(""));
            if !crews.is_empty() {
                v.push(Line::raw("A crew pauses, shuts its agents down and keeps its state; resume it from the list."));
            }
            v.push(Line::raw(""));
            v.push(hint_line(&[("k", "Stop all and quit"), ("esc n", "Cancel")]));
            let h = v.len() as u16 + 3;
            ("Quit", true, v, 90, h)
        }
        Dialog::StopCrew { sid } => {
            let title = app.ctx.store.session(sid).map(|s| s.title).unwrap_or_default();
            let mut v = vec![Line::styled(format!("Stop crew {}?", truncate(&title, 50)), bold())];
            v.push(Line::raw("Its agents shut down and the queue is cleared. Changes stay in place."));
            v.push(Line::raw(""));
            v.push(hint_line(&[("y enter", "Stop"), ("n esc", "Cancel")]));
            let h = v.len() as u16 + 3;
            ("Stop crew", true, v, 76, h)
        }
        Dialog::Delete(x) => {
            let mut v = vec![Line::styled(format!("Move session “{}” to the trash?", truncate(&x.title, 50)), bold())];
            if x.native {
                v.push(Line::styled(format!("Also move the {}", plural(x.files.len(), "native transcript file", "native transcript files")), theme::err()));
                v.extend(x.warning.iter().map(|l| Line::raw(l.clone())));
                v.push(Line::raw(""));
                let iw = usize::from(area.width.min(100)).saturating_sub(6);
                let (line, column) = x.typed.line(Line::raw("Type yes to confirm: "), iw, theme::selected(), true);
                cursor = column.map(|column| (v.len(), column));
                v.push(line);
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
            let w = usize::from(area.width.min(90).saturating_sub(6));
            let rows = pick_rows(p, area);
            let mut v = vec![pick_header(&p.stage), Line::raw("")];
            match p.stage {
                PickStage::Segment => {
                    for i in rows {
                        let s = &p.segs[i];
                        let spans = vec![
                            Span::raw(format!("{}. ", i + 1)),
                            Span::styled(s.agent.name(), theme::agent(s.agent)),
                            Span::raw(format!("  {}  ({})", s.model.as_deref().unwrap_or("?"), plural(s.turns as usize, "prompt", "prompts"))),
                        ];
                        v.push(row_line(spans, i == p.seg_sel, w));
                    }
                }
                PickStage::Target => {
                    for i in rows {
                        let s = &p.targets[i];
                        let mut spans = vec![Span::raw(format!("{}  ", truncate(&s.title, 44)))];
                        spans.extend(theme::agents(&s.chain));
                        spans.push(Span::raw(format!("  {}", home_rel(&app.ctx.paths, &s.cwd))));
                        v.push(row_line(spans, i == p.sel, w));
                    }
                }
            }
            v.push(Line::raw(""));
            v.push(pick_footer());
            ("Attach segment", false, v, 90, 19)
        }
    };
    let _ = h;
    fit_dialog(f, d, title, danger, lines, w, cursor);
}

/// Renders a dialog that fits any terminal: long lines wrap (never cut), and when the dialog is
/// taller than the screen its blank lines go first, then the top padding, then lines from the
/// end of the body, so the last line (the keys) always shows.
fn fit_dialog(f: &mut Frame, dialog: &Dialog, title: &str, danger: bool, mut lines: Vec<Line<'static>>, w: u16, cursor: Option<(usize, usize)>) {
    let area = f.area();
    let w = w.min(area.width);
    let iw = (w as usize).saturating_sub(6).max(1);
    // Keep an active input on a single row, including when a short screen drops body rows.
    let hint = if matches!(dialog, Dialog::Help) { None } else {
        lines.iter().rposition(|line| line.spans.iter().any(|span| span.style == key() && span.content.contains("esc")))
    };
    let tail = if matches!(dialog, Dialog::Help) && title == "Crew keys" { Vec::new() } else {
        hint.map(|i| wrap_line(&lines.remove(i), iw))
            .unwrap_or_else(|| lines.pop().map(|line| wrap_line(&line, iw)).unwrap_or_default())
    };
    let mut body = Vec::new();
    for (row, line) in lines.into_iter().enumerate() {
        if let Some((_, column)) = cursor.filter(|(at, _)| *at == row) {
            body.push((line, Some(column), row));
        } else if matches!(dialog, Dialog::Pick(_)) && row >= 2 {
            body.push((line, None, row));
        } else {
            body.extend(wrap_line(&line, iw).into_iter().map(|line| (line, None, row)));
        }
    }
    let mut pad = 1u16;
    let room = |pad: u16| (area.height as usize).saturating_sub(2 + pad as usize + tail.len());
    if body.len() > room(pad) { body.retain(|(line, cursor, _)| cursor.is_some() || width(&line.spans) > 0); }
    if body.len() > room(pad) { pad = 0; }
    let cap = room(pad);
    // Keep an off-screen input pinned without discarding the warning row underneath it.
    let pinned = if cap > 0 && body.len() > cap {
        body.iter().position(|(_, column, _)| column.is_some()).map(|at| body.remove(at))
    } else { None };
    let cap = cap - usize::from(pinned.is_some());
    let max = body.len().saturating_sub(cap);
    let top = selection::offset(Region::Dialog, 0, max);
    let mut doc = Document::default();
    let mut right = Document::default();
    let columns = matches!(dialog, Dialog::Help) && w == 130;
    for (line, cursor, source) in &body {
        if cursor.is_some() || matches!(dialog, Dialog::Pick(_)) && *source >= 2 {
            doc.skip();
        } else if columns {
            let text = line.to_string();
            let split = text.char_indices().scan(0, |n, (i, c)| {
                let col = *n;
                *n += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                Some((i, col))
            }).find(|(_, col)| *col >= 64).map_or(text.len(), |(i, _)| i);
            doc.push(0, text[..split].trim_end(), false);
            right.push(0, text[split..].trim_end(), false);
        } else {
            doc.line(line, 0, 0);
        }
    }
    let mut body: Vec<_> = body.into_iter().skip(top).take(cap).collect();
    let text_height = body.len() as u16;
    body.extend(pinned);
    let cursor = body.iter().enumerate().find_map(|(row, (_, column, _))| column.map(|column| (row, column)));
    let r = centered(area, w, (body.len() + tail.len()) as u16 + 2 + pad);
    let block = frame(title, danger).padding(Padding::new(2, 2, pad, 0));
    let inner = block.inner(r);
    let text_area = Rect { height: text_height, ..inner };
    if columns {
        selection::register(Region::Dialog, Rect { width: 64, ..text_area }, top, doc.into());
        selection::register(Region::HelpRight, Rect { x: inner.x + 64, width: inner.width - 64, ..text_area }, top, right.into());
    } else {
        selection::register(Region::Dialog, text_area, top, doc.into());
    }
    if matches!(dialog, Dialog::Pick(_)) { mouse::hit(inner, Target::Wheel); }
    for (y, (_, col, source)) in body.iter().enumerate() {
        let area = mouse::row(inner, y);
        let select = |i| mouse::hit(area, Target::Row(i, title.to_string()));
        match dialog {
            Dialog::Rename(d) => if let Some(col) = col { d.title.mouse_line(area, *col); },
            Dialog::Delete(d) => if let Some(col) = col { d.typed.mouse_line(area, *col); },
            Dialog::PullRemote(d) if !d.create && *source == 2 => select(0),
            Dialog::PullRemote(d) if !d.create && *source == 3 => {
                select(1);
                if let Some(column) = col { d.cwd.mouse_line(area, *column); }
            }
            Dialog::Divergence(_) if (2..4).contains(source) => select(*source - 2),
            Dialog::ShareSession(d) => match &d.kind {
                ShareSessionMode::Recovery { .. } if (4..6).contains(source) => select(*source - 4),
                ShareSessionMode::Share { crew_diffs, .. } if (1..=3 + usize::from(crew_diffs.is_some())).contains(source) => select(*source - 1),
                _ => {}
            }
            Dialog::Pick(p) if *source >= 2 => {
                if let Some(i) = pick_rows(p, f.area()).nth(*source - 2) { select(i); }
            }
            _ => {}
        }
    }
    if hint.is_some() {
        for (i, line) in tail.iter().enumerate() { mouse::hints(mouse::row(inner, body.len() + i), line); }
    }
    let lines: Vec<_> = body.into_iter().map(|(line, _, _)| line).chain(tail).collect();
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(lines).block(block), r);
    if let Some((row, column)) = cursor
        && !matches!(dialog, Dialog::PullRemote(p) if p.field != 1 || p.create)
    {
        crew_input::place_cursor(f, inner, Some(column), row);
    }
}

/// The grapheme clusters of `text` with their byte offsets and display widths, measured as
/// `wrap_line` measures them (`#` + U+FE0F is one two-cell cluster).
pub(super) fn grapheme_cells(text: &str) -> Vec<(usize, usize)> {
    unicode_segmentation::UnicodeSegmentation::grapheme_indices(text, true)
        .map(|(i, g)| (i, if g.chars().any(char::is_control) { 1 } else { unicode_width::UnicodeWidthStr::width(g) }))
        .collect()
}

/// The tail of `text` in at most `width` display cells, with a leading … when cut.
pub(super) fn tail_fit(text: &str, width: usize) -> String {
    let cells = grapheme_cells(text);
    if cells.iter().map(|(_, w)| w).sum::<usize>() <= width { return text.to_owned(); }
    let mut used = 1;
    let mut start = text.len();
    for (i, w) in cells.iter().rev().map(|(i, w)| (*i, *w)) {
        used += w;
        if used > width { break; }
        start = i;
    }
    format!("…{}", &text[start..])
}

/// The head of `text` in at most `width` display cells, with a trailing … when cut.
pub(super) fn head_fit(text: &str, width: usize) -> String {
    let cells = grapheme_cells(text);
    if cells.iter().map(|(_, w)| w).sum::<usize>() <= width { return text.to_owned(); }
    let mut used = 1;
    let mut end = 0;
    for (n, (_, w)) in cells.iter().enumerate() {
        used += w;
        if used > width { break; }
        end = cells.get(n + 1).map_or(text.len(), |(i, _)| *i);
    }
    format!("{}…", &text[..end])
}

/// Breaks a styled line into lines of at most `w` columns, at a space where one is near. Columns
/// are display cells: a wide (CJK) character takes two.
pub(super) fn wrap_line(l: &Line<'static>, w: usize) -> Vec<Line<'static>> {
    let w = w.max(1);
    // Cells are whole grapheme clusters (an emoji ZWJ sequence stays one), measured by display width.
    let cells: Vec<(String, Style)> = l
        .spans
        .iter()
        .flat_map(|s| {
            unicode_segmentation::UnicodeSegmentation::graphemes(s.content.as_ref(), true).map(move |g| {
                let g = if g.chars().any(char::is_control) { " ".to_owned() } else { g.to_owned() };
                (g, s.style)
            })
        })
        .collect();
    let widths: Vec<usize> = cells.iter().map(|(g, _)| unicode_width::UnicodeWidthStr::width(g.as_str())).collect();
    let finish = |spans: Vec<Span<'static>>| {
        let mut line = Line::from(spans).style(l.style);
        line.alignment = l.alignment;
        line
    };
    let spans_of = |part: &[(String, Style)]| {
        part.iter().fold(Vec::<Span<'static>>::new(), |mut acc, (g, st)| {
            match acc.last_mut() {
                Some(sp) if sp.style == *st => sp.content.to_mut().push_str(g),
                _ => acc.push(Span::styled(g.clone(), *st)),
            }
            acc
        })
    };
    if widths.iter().sum::<usize>() <= w {
        return vec![finish(spans_of(&cells))];
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < cells.len() {
        // The longest run from `i` that fits in `w` cells (at least one character).
        let mut end = i;
        let mut used = 0;
        let mut half = None;
        while end < cells.len() && (end == i || used + widths[end] <= w) {
            used += widths[end];
            end += 1;
            if half.is_none() && used >= w / 2 { half = Some(end); }
        }
        if end < cells.len() {
            // Break after the last space of the row, unless that leaves it under half full.
            if let Some(sp) = (half.unwrap_or(end).saturating_sub(1)..end).rev().find(|&j| cells[j].0 == " ") {
                end = sp + 1;
            }
        }
        let mut line = finish(spans_of(&cells[i..end]));
        // A trailing empty span records a soft wrap without consuming a display cell.
        if end < cells.len() { line.spans.push(Span::raw("")); }
        out.push(line);
        i = end;
    }
    out
}

/// `,`: tabs over the shared layer, the rows of the current one with who gets each, and a
/// look at the chosen file.
/// The model and effort of a role default: `default (claude-sonnet-5-5)` when none is stored.
fn role_default(app: &App, spec: &crate::crew::config::RoleConfig) -> (String, String) {
    let (model, effort, _) = super::crew_picker::shown_model(app.live.models(spec.agent), &spec.model, &spec.effort);
    let model = if !spec.model.is_empty() { model }
        else if matches!(app.live.models(spec.agent), State::Ready(..)) && !model.ends_with("not offered") { format!("default ({model})") }
        else { "default".into() };
    (model, effort)
}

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
        if st.capturing_key.is_none() && st.editing.is_none() {
            mouse::hit(mouse::part(mouse::row(inner, 0), width(&tabs), sp.width()), Target::Settings(idx));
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
    let ask = usize::from(st.copy.is_some() || st.confirm.is_some() || st.editing.is_some() || st.capturing_key.is_some());
    let bot_gap = usize::from(ih > 6);
    let hints_h = usize::from(ih >= 2);
    let bottom_h = preview_h + ask + bot_gap + hints_h;
    let list_h = ih.saturating_sub(v.len() + bottom_h);
    let start = st.sel.saturating_sub(list_h.saturating_sub(1));
    let browsing = st.capturing_key.is_none() && st.editing.is_none();
    if browsing {
        mouse::hit(inner, Target::Wheel);
        mouse::hit(mouse::row(inner, 0), Target::Cycle(active_tab, settings::Tab::ALL.len()));
    }
    if list_h > 0 {
        if st.entries.is_empty() {
            let empty_msg = if st.tab == settings::Tab::Workspaces {
                "  no remote workspaces configured (run `frag workspace join`)"
            } else {
                "  nothing here yet"
            };
            v.push(Line::styled(empty_msg, theme::dim()));
        } else {
            for (i, e) in st.entries.iter().enumerate().skip(start).take(list_h) {
                if browsing { mouse::hit(mouse::row(inner, v.len()), Target::Row(i, e.name.clone())); }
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
                // A role default names its model as the agent does now.
                let detail = match e.kind {
                    settings::Kind::CrewRole(role) => settings::role_default_detail(&app.ctx.cfg, role, |spec| role_default(app, spec)),
                    _ => e.detail.clone(),
                };
                let detail = match &e.note {
                    Some(n) => format!("{detail} · {n}"),
                    None => detail,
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
            Some(e) if matches!(e.kind, settings::Kind::Workspace { .. }) => {
                if let settings::Kind::Workspace {
                    name,
                    url,
                    role,
                    auto_publish,
                    notes_count,
                    sessions_count,
                    skills_count,
                    has_instructions,
                    last_synced_at,
                } = &e.kind
                {
                    let meta = crate::workspace::load_workspace_assets_meta(&app.ctx.paths, name);
                    let synced = last_synced_at
                        .map(|ts| theme::last_active(Some(ts), now_ms()))
                        .unwrap_or_else(|| "never".to_string());
                    let skill_names = if meta.skills.is_empty() {
                        "none".to_string()
                    } else {
                        meta.skills
                            .iter()
                            .map(|sk| format!("{} (v{})", sk.name, sk.version))
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let mut lines = vec![
                        format!("URL: {url}  ·  Role: {role}  ·  Auto-publish: {auto_publish}"),
                        format!(
                            "Last synced: {synced}  ·  Notes: {notes_count}  ·  Sessions: {sessions_count}  ·  Skills: {skills_count}"
                        ),
                        format!("Skills: {skill_names}"),
                    ];
                    let inst_path = crate::workspace::workspace_instructions_path(&app.ctx.paths, name);
                    if *has_instructions || inst_path.is_file() {
                        let inst = std::fs::read_to_string(&inst_path).unwrap_or_default();
                        let preview: Vec<String> = inst
                            .lines()
                            .map(str::trim)
                            .filter(|l| !l.is_empty())
                            .take(3)
                            .map(str::to_string)
                            .collect();
                        if !preview.is_empty() {
                            lines.push("Instructions:".to_string());
                            lines.extend(preview);
                        }
                    }
                    lines
                } else {
                    Vec::new()
                }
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
            Some(e) if matches!(e.kind, settings::Kind::CrewRole(_)) => vec![
                "Default for new crews: the `default` preset and presets that leave this role out.".into(),
                "a agent · m model · e effort, from what the agents offer now · x back to the built-in default ([crew.roles] in config.toml)".into(),
            ],
            Some(e) if matches!(e.kind, settings::Kind::CrewPreset(_)) => vec![
                e.detail.clone(),
                "r renames · x deletes (asks twice) · [crew.presets] in config.toml, a backup is written first".into(),
            ],
            Some(e) if e.path.is_some() => vec!["(no file yet: enter creates it)".into()],
            Some(e) => vec![e.detail.clone(), "An agent's own server: frag reads it and never changes it. y copies it into mcp.toml, so every agent gets it.".into()],
            None => Vec::new(),
        };
        let preview = v.len();
        for l in text.into_iter().chain(std::iter::repeat(String::new())).take(preview_h - 1) {
            v.push(Line::styled(truncate(&l.replace('\t', "    "), w), theme::dim()));
        }
        let rect = Rect { y: inner.y + preview as u16, height: (v.len() - preview) as u16, ..inner };
        selection::register(Region::Dialog, rect.intersection(inner), 0, Document::lines(&v[preview..]).into());
    }
    let mut cursor = None;
    if let Some((edit, text)) = &st.editing {
        let style = theme::warn().add_modifier(Modifier::BOLD);
        let label = format!("New name for {} › ", head_fit(edit, w.saturating_sub(25)));
        let (line, column) = text.line(Line::styled(label, style), w, style, st.picker.is_none());
        cursor = column.map(|column| (v.len(), column));
        v.push(line);
    } else if let Some(e) = sel.filter(|_| st.confirm.is_some()) {
        v.push(Line::styled(truncate(&format!("x again deletes preset {} from config.toml (a backup is written first)", e.name), w), theme::warn()));
    } else     if let Some(action) = st.capturing_key {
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
        if st.tab == settings::Tab::Config {
            keys.insert(0, ("m", if app.ctx.cfg.frag.mouse { "Mouse on" } else { "Mouse off" }, 0));
        }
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
        } else if st.tab == settings::Tab::Workspaces {
            if !app.ctx.cfg.workspaces.remote.is_empty() {
                keys.push(("R", "Sync", 1));
            }
        } else if st.tab == settings::Tab::Roles {
            if st.editing.is_some() {
                keys = vec![("enter", "Save", 0), ("esc", "Cancel", 0)];
            } else {
                match sel.map(|e| &e.kind) {
                    Some(settings::Kind::CrewRole(_)) => keys.extend([("a", "Agent", 0), ("m", "Model", 0), ("e", "Effort", 0), ("x", "Reset", 1)]),
                    Some(settings::Kind::CrewPreset(_)) => keys.extend([("r", "Rename", 0), ("x", "Delete", 0)]),
                    _ => if sel.is_some_and(|e| e.path.is_some()) { keys.push(("enter", "Edit prompt", 0)); },
                }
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
        let line = Line::from(fit_hints(&keys, w));
        mouse::hints(mouse::row(inner, v.len()), &line);
        v.push(line);
    }
    if let (Some((_, text)), Some((y, col))) = (&st.editing, cursor) { text.mouse_line(mouse::row(inner, y), col); }
    f.render_widget(Paragraph::new(v), inner);
    if let Some((row, column)) = cursor { crew_input::place_cursor(f, inner, Some(column), row); }
    if let Some((_, picker)) = &st.picker {
        f.buffer_mut().set_style(inner, theme::dim());
        picker.draw(f, area, super::crew_picker::Data { catalog: app.live.models(picker.agent()),
            agents: &app.ctx.cfg.enabled_agents(), quotas: &app.live.quotas(&app.ctx.cfg), hints: &[] });
    }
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
    let (topics, cursor) = input_field("Topics", &p.topics_input, p.field == 1, w, plain());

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
        field("Workspace", ws_val, p.field == 0),
        topics,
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
            (if p.field == 1 { "ctrl+x" } else { "x" }, redact_label, 0),
            ("enter", "Publish", 0),
            ("esc", "Back", 0),
        ],
        w,
    )));
    if v.len() > 4 {
        let text = Rect { y: inner.y + 3, height: (v.len() - 4) as u16, ..inner };
        selection::register(Region::Dialog, text.intersection(inner), 0, Document::lines(&v[3..v.len() - 1]).into());
    }
    mouse::hit(mouse::row(inner, 1), Target::Row(0, "workspace".into()));
    mouse::hit(mouse::row(inner, 2), Target::Row(1, "topics".into()));
    if let Some(column) = cursor { p.topics_input.mouse_line(mouse::row(inner, 2), column); }
    mouse::hints(mouse::row(inner, v.len() - 1), v.last().unwrap());
    f.render_widget(Paragraph::new(v), inner);
    crew_input::place_cursor(f, inner, cursor.filter(|_| p.field == 1), 2);
}

/// The quota as the Usage dialog shows it.
fn live_quota(live: &Live, agent: AgentKind) -> LiveQuota {
    let status = match live.quota(agent) {
        State::Ready(quota, _) => return quota,
        State::Loading => "loading…".to_owned(),
        State::Unavailable(reason) => format!("unavailable: {reason}"),
    };
    LiveQuota { status: Some(status), ..LiveQuota::default() }
}

fn draw_usage(f: &mut Frame, u: &UsageForm, app: &App, area: Rect) {
    let h = if area.height <= 10 { area.height } else { area.height.saturating_sub(2) };
    let r = centered(area, 110, h);
    f.render_widget(Clear, r);
    let pad = u16::from(r.height > 10);
    let now = now_ms();
    let agents: Vec<AgentUsage> = u.agents.iter().filter(|a| u.shown().contains(&a.agent))
        .map(|a| AgentUsage { live: live_quota(&app.live, a.agent), ..a.clone() }).collect();
    let title = if app.live.refreshing(&u.shown()) {
        let spin = SPIN[((u.started.elapsed().as_millis() / 90) as usize) % SPIN.len()];
        format!("Usage {spin} refreshing")
    } else if let Some(oldest) = agents.iter().map(|a| a.live.fetched_at_ms).filter(|&at| at > 0).min() {
        format!("Usage · {}", theme::last_active(Some(oldest), now))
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
        let key = crossterm::event::KeyCode::Char((b'1' + i as u8) as char);
        mouse::hit(mouse::part(mouse::row(inner, 0), width(&tab_line), t.title().len() + 2), Target::Key(key.into()));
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

    let age = |agent, window: &crate::usage::QuotaWindow| Span::styled(format!(" · {}", app.live.window_age(agent, window)), theme::dim());
    match u.tab {
        UsageTab::Overview => {
            let narrow = w < 72;
            for (idx, a) in agents.iter().enumerate() {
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
                    } else if let Some(error) = &a.live.status {
                        error.clone()
                    } else {
                        format!("{} · live", a.live.source)
                    };
                    let used_w: usize = head.iter().map(Span::width).sum();
                    let pad_n = w.saturating_sub(used_w + badge.chars().count());
                    if pad_n >= 2 {
                        head.push(Span::raw(" ".repeat(pad_n)));
                        let badge_style = if a.live.limits.is_empty() || a.live.status.is_some() { theme::warn() } else { theme::ok() };
                        head.push(Span::styled(badge, badge_style));
                    }
                }
                body.push(Line::from(head));

                if a.live.limits.is_empty() {
                    let msg = a.live.status.as_deref().unwrap_or("no live limits");
                    body.push(Line::styled(format!("  {msg}"), theme::dim()));
                } else if narrow {
                    // The two general windows share a line when both fit with reset time and age.
                    let pair = if w >= 54 { 2 } else { 1 };
                    let (first, rest) = a.live.limits.split_at(pair.min(a.live.limits.len()));
                    for windows in std::iter::once(first).chain(rest.chunks(1)) {
                        let mut row: Vec<Span<'static>> = Vec::new();
                        for win in windows {
                            if !row.is_empty() { row.push(Span::raw("  ")); }
                            row.push(Span::raw(format!("{} ", short_window_label(&win.label))));
                            row.extend(quota_bar(win.percent, 6));
                            let pct = (win.percent * 100.0).round() as u32;
                            row.push(Span::styled(format!(" {pct:>3}%"), theme::quota(win.percent)));
                            let rst = crate::usage::format_reset(win.resets_at_ms, now, true);
                            if !rst.is_empty() {
                                row.push(Span::styled(format!(" {rst}"), theme::dim()));
                            }
                            row.push(age(a.agent, win));
                        }
                        body.push(Line::from(row));
                    }
                } else {
                    for win in &a.live.limits {
                        let mut row: Vec<Span<'static>> = vec![Span::raw(format!("{:<15}", truncate(&win.label, 14)))];
                        row.extend(quota_bar(win.percent, 20));
                        let pct = (win.percent * 100.0).round() as u32;
                        row.push(Span::styled(format!(" {:>3}%  ", pct), theme::quota(win.percent)));
                        let rst = crate::usage::format_reset(win.resets_at_ms, now, false);
                        let rst_style = if win.percent >= 0.9 { theme::err() } else { theme::dim() };
                        row.push(Span::styled(rst, rst_style));
                        row.push(age(a.agent, win));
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
            if let Some(a) = agents.iter().find(|x| x.agent == agent) {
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
                        row.push(Span::styled(format!(" {:>3}%  ", pct), theme::quota(win.percent)));
                        let rst = crate::usage::format_reset(win.resets_at_ms, now, false);
                        row.push(Span::styled(rst, if win.percent >= 0.9 { theme::err() } else { theme::dim() }));
                        row.push(age(a.agent, win));
                        body.push(Line::from(row));
                    }
                    if let Some(st) = &a.live.status {
                        body.push(Line::styled(st.clone(), theme::warn()));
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
    let offset = selection::offset(Region::Dialog, 0, body.len() - shown);
    let text = Rect { y: inner.y + v.len() as u16, height: shown as u16, ..inner };
    selection::register(Region::Dialog, text.intersection(inner), offset, Document::lines(&body).into());
    v.extend(body.into_iter().skip(offset).take(shown));
    for _ in shown..body_budget {
        v.push(Line::raw(""));
    }

    if ih > 8 {
        v.push(Line::raw(""));
    }
    let hints_line = fit_hints(&[("←→", "Tab", 1), ("1-4", "Agent", 2), ("r", "Refresh", 0), ("esc", "Close", 0)], w);
    let line = Line::from(hints_line);
    mouse::hints(mouse::row(inner, v.len()), &line);
    mouse::hit(inner, Target::Cycle(tabs.iter().position(|t| t == &u.tab).unwrap_or(0), tabs.len()));
    v.push(line);
    f.render_widget(Paragraph::new(v), inner);
}

fn quota_bar(percent: f64, width: usize) -> Vec<Span<'static>> {
    let filled = ((percent.clamp(0.0, 1.0) * width as f64).round() as usize).min(width);
    let empty = width.saturating_sub(filled);
    let fill_glyph = "█";
    let empty_glyph = if theme::colored() { "█" } else { "░" };
    vec![
        Span::styled(fill_glyph.repeat(filled), theme::quota(percent)),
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
