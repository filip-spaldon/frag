//! Rendering. Styles and text formats come from `theme` (ANSI palette only, `NO_COLOR` aware).

use super::app::*;
use super::theme::{self, accent, bold, key, line, plain};
use crate::cli::{self, home_rel, truncate};
use crate::config::Paths;
use crate::launch::PLACEHOLDER_TITLE;
use crate::model::{ItemKind, now_ms};
use crate::store::{SearchHit, SegmentRow, SessionRow};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Cell, Clear, Padding, Paragraph, Row, Table, Wrap};
use std::collections::HashMap;

pub fn draw(f: &mut Frame, app: &mut App) {
    let [top, gap, body, foot] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Min(3), Constraint::Length(1)]).areas(f.area());
    if matches!(app.screen, Screen::Detail(_)) {
        draw_detail(f, top, body, app);
    } else {
        draw_tabs(f, top, app);
        if app.search.is_some() {
            draw_search(f, body, app);
        } else {
            if app.view == View::Hidden {
                draw_hidden_note(f, gap);
            }
            draw_list(f, body, app);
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
    let mut v = Vec::new();
    for (i, (k, what)) in pairs.iter().enumerate() {
        if i > 0 {
            v.push(Span::raw("   "));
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
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let tail: String = s.chars().skip(n - (max - 1)).collect();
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

fn draw_tabs(f: &mut Frame, area: Rect, app: &App) {
    let mut left = vec![Span::styled("◆ frag", theme::brand()), Span::raw("   ")];
    for (i, v) in View::ALL.into_iter().enumerate() {
        if i > 0 {
            left.push(Span::raw(" "));
        }
        let label = format!(" {} {} ", v.title(), app.counts[i]);
        left.push(if v == app.view { Span::styled(label, theme::pill()) } else { Span::raw(label) });
    }
    let filter = match app.filter {
        Filter::Cwd => format!("this folder {}", home_rel(&app.ctx.paths, &app.cwd)),
        other => other.label(),
    };
    let mut right = vec![Span::raw("Filter: "), Span::styled(filter, bold()), Span::raw("    ")];
    right.extend(hints(&[("?", "Keys")]));
    f.render_widget(Paragraph::new(spread(left, right, area.width as usize)), area);
}

fn draw_hidden_note(f: &mut Frame, area: Rect) {
    let mut l = vec![Span::raw(
        "  Hidden automatically: subagents, one-shot runs (claude -p, codex exec), no task, no reply, test prompts, shorter copies.   ",
    )];
    l.extend(hints(&[("r", "Show again")]));
    f.render_widget(Paragraph::new(Line::from(l)), area);
}

fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    let l = if let Some(b) = &app.busy {
        Line::from(vec![Span::styled("… ", key()), Span::styled(b.clone(), bold())])
    } else if let Some(m) = &app.msg {
        let text = m.text.replace('\n', " ");
        if m.err {
            Line::from(vec![Span::styled("✗ ", theme::err()), Span::styled(text, theme::err())])
        } else {
            Line::from(vec![Span::styled("✓ ", theme::ok()), Span::raw(text)])
        }
    } else if app.search.is_some() {
        let mut v = vec![Span::raw("type to search   ")];
        v.extend(hints(&[("↑↓", "Move"), ("enter", "Open at this prompt"), ("esc", "Close")]));
        Line::from(v)
    } else if matches!(app.screen, Screen::Detail(_)) {
        Line::from(hints(&[
            ("↑↓", "Scroll"),
            ("PgUp PgDn", "Page"),
            ("g G", "Start/End"),
            ("o", "Tool outputs"),
            ("enter", "Continue"),
            ("t", "Transfer"),
            ("esc", "Back"),
        ]))
    } else {
        let status = match app.view {
            View::Active => ("a", "Archive"),
            View::Archived => ("r", "Reopen"),
            View::Hidden => ("r", "Show again"),
            View::Trashed => ("r", "Restore"),
        };
        Line::from(hints(&[
            ("enter", "Continue"),
            ("t", "Transfer"),
            ("n", "New"),
            ("/", "Search"),
            ("v", "Details"),
            ("f", "Filter"),
            ("tab", "View"),
            status,
            ("d", "Delete"),
            ("?", "All keys"),
            ("q", "Quit"),
        ]))
    };
    f.render_widget(Paragraph::new(l), area);
}

// ---------- session list ----------

fn draw_list(f: &mut Frame, area: Rect, app: &mut App) {
    let hidden = app.view == View::Hidden;
    let block = pane(if hidden { "Hidden sessions" } else { "Sessions" }, false);
    let inner = block.inner(area);
    let w = inner.width as usize;
    // Fixed columns; the folder gets up to 26 of the rest, the session title all the others.
    let reason_w = if hidden { 14 + 2 } else { 0 };
    let rest = w.saturating_sub(13 + 7 + 11 + 12 + 5 * 2 + reason_w);
    let folder_w = (rest / 3).min(26);
    let session_w = rest - folder_w;
    let mut widths = vec![session_w];
    if hidden {
        widths.push(14);
    }
    widths.extend([13, folder_w, 7, 11, 12]);

    let mut head = vec![Cell::from("  Session")];
    if hidden {
        head.push(Cell::from("Hidden because"));
    }
    head.extend([
        Cell::from("Agent"),
        Cell::from("Folder"),
        Cell::from(Line::from("Prompts").right_aligned()),
        Cell::from(Line::from("Dialog size").right_aligned()),
        Cell::from("Last active"),
    ]);
    let header = Row::new(head).style(bold()).bottom_margin(1);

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
            if hidden {
                let reason = theme::hidden_label(s.hidden.as_deref().unwrap_or("")).to_string();
                cells.push(Cell::from(Span::styled(reason, theme::warn())));
            }
            cells.push(Cell::from(Line::from(theme::agents(&s.chain))));
            cells.push(Cell::from(truncate_left(&home_rel(paths, &s.cwd), folder_w)));
            cells.push(Cell::from(Line::from(s.turns.to_string()).right_aligned()));
            cells.push(Cell::from(Line::from(theme::tokens(cli::size_tokens(cfg, s))).right_aligned()));
            cells.push(Cell::from(theme::last_active(s.last_activity_at.or(Some(s.updated_at)), now)));
            let row = Row::new(cells);
            if on { row.style(theme::selected()) } else { row }
        })
        .collect();
    let table = Table::new(rows, widths.into_iter().map(|c| Constraint::Length(c as u16))).header(header).column_spacing(2);
    app.table.select(if app.sessions.is_empty() { None } else { Some(app.sel) });
    f.render_stateful_widget(table, inner, &mut app.table);
    if inner.height > 1 {
        f.render_widget(Paragraph::new(Span::styled("─".repeat(w), line())), Rect { y: inner.y + 1, height: 1, ..inner });
    }

    let n = app.sessions.len();
    let visible = (inner.height as usize).saturating_sub(2);
    let first = app.table.offset();
    let block = if n > 0 && visible > 0 { block.title_bottom(edge(format!("{}–{} of {n}", first + 1, (first + visible).min(n)))) } else { block };
    f.render_widget(block, area);
    if n == 0 && inner.height > 0 {
        let y = inner.y + 3.min(inner.height - 1);
        let mut l = vec![Span::raw("No sessions in this view.   ")];
        l.extend(hints(&[("n", "New session"), ("tab", "Other views"), ("f", "Filter")]));
        f.render_widget(Paragraph::new(Line::from(l)), Rect { y, height: 1, ..inner });
    }
}

// ---------- search ----------

fn draw_search(f: &mut Frame, area: Rect, app: &mut App) {
    let now = now_ms();
    let view = app.view.title();
    let paths = app.ctx.paths.clone();
    let Some(s) = &mut app.search else { return };
    let [input, list] = Layout::vertical([Constraint::Length(3), Constraint::Min(3)]).areas(area);

    let mut counts: HashMap<&str, usize> = HashMap::new();
    for h in &s.hits {
        *counts.entry(h.session_id.as_str()).or_default() += 1;
    }
    let block = pane(&format!("Search in {view}"), true);
    let inner = block.inner(input);
    f.render_widget(block, input);
    let status = match (s.query.is_empty(), s.hits.len()) {
        (true, _) => "type to search".to_string(),
        (false, 0) => "no matches".to_string(),
        (false, n) if n >= SEARCH_LIMIT => format!("newest {n} matches in {}", plural(counts.len(), "session", "sessions")),
        (false, n) => format!("{} in {}", plural(n, "match", "matches"), plural(counts.len(), "session", "sessions")),
    };
    let query = vec![Span::styled("/ ", key()), Span::raw(s.query.clone()), Span::raw("▏")];
    f.render_widget(Paragraph::new(spread(query, vec![Span::raw(status)], inner.width as usize)), inner);

    let block = pane("Matches by session", false);
    let inner = block.inner(list);
    let w = inner.width as usize;
    let head = Line::from(format!("{:>8}  {:<12}  Match", "Prompt", "Time")).style(bold());
    f.render_widget(Paragraph::new(head), Rect { height: 1.min(inner.height), ..inner });
    if inner.height > 1 {
        f.render_widget(Paragraph::new(Span::styled("─".repeat(w), line())), Rect { y: inner.y + 1, height: 1, ..inner });
    }
    let body = Rect { y: inner.y + 2.min(inner.height), height: inner.height.saturating_sub(2), ..inner };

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
            lines.push(group_head(h, s.sessions.get(&h.session_id), counts[h.session_id.as_str()], &paths, w, now));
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
    if sel_top < s.scroll {
        s.scroll = sel_top;
    }
    if sel_line >= s.scroll + h {
        s.scroll = sel_line + 1 - h;
    }
    f.render_widget(Paragraph::new(lines).scroll((s.scroll as u16, 0)), body);
    let block = if s.hits.is_empty() { block } else { block.title_bottom(edge(format!("match {} of {}", s.sel + 1, s.hits.len()))) };
    f.render_widget(block, list);
}

/// Session title, and on the right its agents, folder, number of matches and last activity.
fn group_head(h: &SearchHit, s: Option<&SessionRow>, n: usize, paths: &Paths, w: usize, now: i64) -> Line<'static> {
    let mut right = Vec::new();
    if let Some(s) = s {
        right.extend(theme::agents(&s.chain));
        right.push(Span::raw(format!(" · {} · ", home_rel(paths, &s.cwd))));
    }
    right.push(Span::raw(plural(n, "match", "matches")));
    if let Some(t) = s.and_then(|s| s.last_activity_at) {
        right.push(Span::raw(format!(" · {}", theme::last_active(Some(t), now))));
    }
    let title = truncate(&h.session_title, w.saturating_sub(width(&right) + 2).max(10));
    spread(vec![Span::styled(title, bold())], right, w)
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
    let now = now_ms();
    let view = app.view.title();
    let paths = app.ctx.paths.clone();
    let Screen::Detail(d) = &app.screen else { return };
    let (dialog, markers, io) = app.tokens(&d.session);
    let total = cli::size_tokens(&app.ctx.cfg, &d.session);
    let Screen::Detail(d) = &mut app.screen else { return };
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
    let (show_over, show_segs) = (body.height >= 6 + seg_h + 6, body.height >= seg_h + 6);
    let mut cons = Vec::new();
    if show_over {
        cons.push(Constraint::Length(6));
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
        let lines = vec![
            pair_line(("Agent", agents), ("Folder", v(home_rel(&paths, &s.cwd))), half),
            pair_line(("Status", status), ("Last active", v(theme::last_active(s.last_activity_at.or(Some(s.updated_at)), now))), half),
            pair_line(("Prompts", v(s.turns.to_string())), ("Started", v(theme::date_time(started))), half),
            pair_line(("Dialog size", size), ("Tool I/O", v(theme::tokens(io))), half),
        ];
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
    let block = pane("Conversation", false).title(edge_spans(note));
    let inner = block.inner(conv);
    d.view_h = inner.height as usize;
    d.ensure_lines(inner.width as usize);
    d.scroll = d.scroll.min(d.lines.len().saturating_sub(d.view_h));
    let w = inner.width as usize;
    let shown: Vec<Line> = d.lines.iter().skip(d.scroll).take(d.view_h).map(|l| dialog_line(l, w)).collect();
    let block = if d.lines.len() > d.view_h {
        block.title_bottom(edge(format!("{}%", d.scroll * 100 / (d.lines.len() - d.view_h))))
    } else {
        block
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

/// A form field: choices as `‹ value ›`, text with a cursor when focused.
fn field(label: &str, value: String, active: bool, text: bool) -> Line<'static> {
    let mark = if active { Span::styled("▸ ", accent()) } else { Span::raw("  ") };
    let label = Span::styled(format!("{label:<10}"), if active { bold() } else { plain() });
    let v = match (text, active) {
        (true, true) => format!(" {value}▏ "),
        (true, false) => format!(" {value} "),
        _ => format!(" ‹ {value} › "),
    };
    Line::from(vec![mark, label, Span::styled(v, if active { theme::selected() } else { plain() })])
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
        Dialog::Help => {
            let keys = [
                ("↑↓  j k", "Move"),
                ("g  G", "Top / bottom"),
                ("enter", "Continue (asks which agent when it is in both)"),
                ("t", "Continue in another agent"),
                ("n", "New session"),
                ("/", "Search all sessions, live"),
                ("f", "Filter: all / Claude / Codex / this folder"),
                ("tab  A", "Views: Active / Archived / Hidden / Trash"),
                ("v", "Details (o shows tool outputs)"),
                ("a  r", "Archive / reopen (r also restores trashed files"),
                ("", "and shows a hidden session again)"),
                ("d", "Delete: move to the trash, optionally the native files"),
                ("m", "Attach a segment to another session"),
                ("R", "Re-index"),
                ("q  esc", "Quit / back, close"),
            ];
            let n = keys.len() as u16;
            let lines = keys.into_iter().map(|(k, what)| Line::from(vec![Span::styled(format!("{k:<10}"), key()), Span::raw(what)])).collect();
            ("Keys", false, lines, 72, n + 3)
        }
        Dialog::New(n) => {
            let state = folder_state(&app.ctx.paths.home, &n.cwd);
            let mut v = vec![
                field("Agent", n.agent.name().to_string(), n.field == 0, false),
                field("Model", n.model.cur().to_string(), n.field == 1, false),
                field("Effort", n.effort.cur().to_string(), n.field == 2, false),
                folder_field(&n.cwd, state, n.field == 3),
                field("Title", n.title.clone(), n.field == 4, true),
                Line::raw(""),
            ];
            if n.create {
                let p = folder_path(&app.ctx.paths.home, &n.cwd).map(|p| p.display().to_string()).unwrap_or_default();
                v.push(Line::styled(format!("Folder {} does not exist. Create it?", truncate_left(&p, 50)), bold()));
                v.push(hint_line(&[("y enter", "Create and start"), ("n esc", "Back")]));
            } else {
                v.push(hint_line(&[("tab ↑↓", "Field"), ("←→", "Change"), ("enter", "Start"), ("esc", "Cancel")]));
            }
            if let Some(e) = &n.error {
                v.push(Line::raw(""));
                v.push(Line::styled(e.clone(), theme::err()));
            }
            let h = 10 + if n.create { 1 } else { 0 } + if n.error.is_some() { 2 } else { 0 };
            ("New session", false, v, 90, h)
        }
        Dialog::Continue(c) => {
            let w = 92usize - 6;
            let mut v = vec![Line::styled(format!("“{}” is in Claude and Codex. Continue in:", truncate(&c.title, 50)), bold()), Line::raw("")];
            for (i, o) in c.opts.iter().enumerate() {
                let state = if o.last {
                    "latest · resumes its session".to_string()
                } else if o.behind == 0 {
                    "up to date · resumes its session".to_string()
                } else {
                    format!("{} behind · catches up in a new {} session", plural(o.behind as usize, "prompt", "prompts"), o.agent.name())
                };
                let spans = vec![
                    Span::styled(format!("{:<8}", o.agent.name()), theme::agent(o.agent).add_modifier(Modifier::BOLD)),
                    Span::raw(format!("{:<18}", truncate(o.model.as_deref().unwrap_or("–"), 17))),
                    Span::raw(state),
                ];
                v.push(row_line(spans, i == c.sel, w));
                match &o.plan {
                    Some(Ok(p)) => v.push(Line::from(vec![Span::raw(format!("{:<28}", "")), Span::raw(format!("gets {p}"))])),
                    Some(Err(e)) => v.push(Line::from(vec![Span::raw(format!("{:<28}", "")), Span::styled(format!("cannot catch up: {e}"), theme::err())])),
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
    let r = centered(area, w, h);
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(lines).block(frame(title, danger)).wrap(Wrap { trim: false }), r);
}

fn draw_transfer(f: &mut Frame, t: &TransferForm, area: Rect) {
    let r = centered(area, 100, 19);
    f.render_widget(Clear, r);
    let block = frame("Continue in another agent", false);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let w = inner.width as usize;
    let [head, _, fields, _, preview, _, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(5),
        Constraint::Length(1),
        Constraint::Length(6),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);

    let now_in = vec![Span::raw("now in "), Span::styled(t.last_agent.name(), theme::agent(t.last_agent).add_modifier(Modifier::BOLD))];
    let title = vec![Span::styled(truncate(&t.title, w.saturating_sub(20)), bold())];
    f.render_widget(Paragraph::new(spread(title, now_in, w)), head);

    let target = t.target.name();
    let note = match t.mode.cur() {
        "seeded" => format!("empty {target} session; the agent reads the conversation via frag"),
        "native" => format!("new {target} session with the conversation as its history"),
        _ => format!("picks native: new {target} session with the conversation as history"),
    };
    let mut mode = field("Mode", t.mode.cur().to_string(), t.field == 3, false);
    mode.spans.push(Span::raw(format!("   {note}")));
    let (cap, mut tail) = match (t.editing.as_ref(), t.cap) {
        (Some(b), _) => (Span::styled(format!(" {b}▏ "), theme::selected()), Vec::new()),
        (None, Some(c)) => (Span::raw(format!(" {c} tokens ")), vec![Span::raw("override · ")]),
        (None, None) => (Span::raw(format!(" {} tokens ", k(t.cap_default as i64))), vec![Span::raw("from config · ")]),
    };
    tail.extend(if t.editing.is_some() { hints(&[("enter", "Apply"), ("esc", "Cancel")]) } else { hints(&[("e", "change")]) });
    let mut budget = vec![Span::raw(format!("  {:<10}", "Budget")), cap, Span::raw("  ")];
    budget.extend(tail);
    let lines = vec![
        field("Agent", target.to_string(), t.field == 0, false),
        field("Model", t.model.cur().to_string(), t.field == 1, false),
        field("Effort", t.effort.cur().to_string(), t.field == 2, false),
        mode,
        Line::from(budget),
    ];
    f.render_widget(Paragraph::new(lines), fields);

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
            pair("Window", format!("{} · budget {}", k(p.window as i64), k(p.budget))),
            pair("Plan", p.plan.clone()),
            pair("Summary", p.summary.clone()),
        ],
        Err(e) => vec![Line::styled(format!("preview failed: {e}"), theme::err())],
    };
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), pi);
    f.render_widget(
        Paragraph::new(hint_line(&[("tab", "Next field"), ("←→", "Change"), ("e", "Budget"), ("enter", "Transfer"), ("esc", "Cancel")])),
        keys,
    );
}
