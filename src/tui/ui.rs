//! Rendering. Only terminal-default colors: bold, dim and reversed text.

use super::app::*;
use crate::cli::{chain_str, home_rel, relative_time, truncate};
use crate::model::now_ms;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, Wrap};

fn bold() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}
fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}
fn rev() -> Style {
    Style::default().add_modifier(Modifier::REVERSED)
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let [head, body, foot] = Layout::vertical([Constraint::Length(1), Constraint::Min(3), Constraint::Length(1)]).areas(f.area());
    match &app.screen {
        Screen::List => {
            draw_header(f, head, app);
            if app.search.is_some() {
                draw_search(f, body, app);
            } else {
                draw_list(f, body, app);
            }
        }
        Screen::Detail(_) => draw_detail(f, head, body, app),
    }
    draw_footer(f, foot, app);
    if let Some(d) = &app.dialog {
        draw_dialog(f, d, app);
    }
}

fn draw_header(f: &mut Frame, area: Rect, app: &App) {
    let l = Line::from(vec![
        Span::styled("frag ", bold()),
        Span::styled(format!(" {} ", app.view.label()), rev()),
        Span::raw(format!(" filter: {}  ", app.filter.label())),
        Span::styled(format!("{} session(s)   ? help", app.sessions.len()), dim()),
    ]);
    f.render_widget(Paragraph::new(l), area);
}

fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    let l = if let Some(b) = &app.busy {
        Line::styled(b.clone(), bold())
    } else if let Some(m) = &app.msg {
        let st = if m.err { Style::default().fg(Color::Red).add_modifier(Modifier::BOLD) } else { bold() };
        Line::styled(m.text.replace('\n', " "), st)
    } else {
        let hint = match (&app.screen, app.search.is_some()) {
            (_, true) => "type to search  ↑↓ move  enter open at turn  esc cancel",
            (Screen::List, _) => "↑↓ move  enter continue  t transfer  n new  / search  f filter  v detail  a archive  r reopen  d delete  m attach  A view  R refresh  q quit",
            (Screen::Detail(_), _) => "↑↓ PgUp PgDn scroll  g/G ends  o tool outputs  enter continue  t transfer  esc back",
        };
        Line::styled(hint, dim())
    };
    f.render_widget(Paragraph::new(l), area);
}

fn draw_list(f: &mut Frame, area: Rect, app: &mut App) {
    let now = now_ms();
    let header = Row::new(["status", "title", "agents", "cwd", "size", "last activity"].map(|h| Cell::from(h).style(bold())));
    let rows: Vec<Row> = app
        .sessions
        .iter()
        .map(|s| {
            // A hidden session shows why it is hidden (`curation::reason`).
            let st = match (s.status.as_str(), &s.hidden) {
                ("active", Some(h)) => h.as_str(),
                ("active", None) => "active",
                ("archived", _) => "archiv",
                _ => "trash",
            };
            Row::new(vec![
                Cell::from(st).style(dim()),
                Cell::from(truncate(&s.title, 80)),
                Cell::from(chain_str(&s.chain)),
                Cell::from(truncate(&home_rel(&app.ctx.paths, &s.cwd), 60)).style(dim()),
                Cell::from(app.size_k(s)).style(dim()),
                Cell::from(relative_time(s.last_activity_at.or(Some(s.updated_at)), now)).style(dim()),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(10),
        Constraint::Fill(3),
        Constraint::Length(6),
        Constraint::Fill(2),
        Constraint::Length(10),
        Constraint::Length(13),
    ];
    let table = Table::new(rows, widths).header(header).row_highlight_style(rev()).column_spacing(2);
    app.table.select(if app.sessions.is_empty() { None } else { Some(app.sel) });
    f.render_stateful_widget(table, area, &mut app.table);
    if app.sessions.is_empty() {
        let r = Rect { y: area.y + 2.min(area.height.saturating_sub(1)), height: 1, ..area };
        f.render_widget(Paragraph::new(Line::styled("no sessions in this view (n new session, A other views, f filter)", dim())), r);
    }
}

fn draw_search(f: &mut Frame, area: Rect, app: &App) {
    let Some(s) = &app.search else { return };
    let [inp, list] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
    f.render_widget(Paragraph::new(Line::from(vec![Span::styled("/ ", bold()), Span::raw(s.query.clone()), Span::styled("▏", dim())])), inp);
    let w = list.width as usize;
    let rows: Vec<Row> = s
        .hits
        .iter()
        .map(|h| {
            Row::new(vec![
                Cell::from(truncate(&h.session_title, 28)).style(bold()),
                Cell::from(format!("t{}", h.turn)).style(dim()),
                Cell::from(h.kind.as_str()).style(dim()),
                Cell::from(truncate(&h.snippet, w.saturating_sub(50).max(10))),
            ])
        })
        .collect();
    let table = Table::new(rows, [Constraint::Length(28), Constraint::Length(6), Constraint::Length(10), Constraint::Fill(1)])
        .row_highlight_style(rev())
        .column_spacing(1);
    let mut st = ratatui::widgets::TableState::default();
    st.select(if s.hits.is_empty() { None } else { Some(s.sel) });
    f.render_stateful_widget(table, list, &mut st);
    if s.hits.is_empty() && !s.query.is_empty() {
        let r = Rect { height: 1, ..list };
        f.render_widget(Paragraph::new(Line::styled("no matches", dim())), r);
    }
}

fn draw_detail(f: &mut Frame, head: Rect, body: Rect, app: &mut App) {
    let sizes = if let Screen::Detail(d) = &app.screen { app.detail_sizes(d) } else { String::new() };
    let paths = app.ctx.paths.clone();
    let Screen::Detail(d) = &mut app.screen else { return };
    let s = &d.session;
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(truncate(&s.title, 80), bold()),
            Span::styled(format!("  [{}] {}  {}", chain_str(&s.chain), home_rel(&paths, &s.cwd), s.status), dim()),
        ])),
        head,
    );
    let seg_h = (d.segs.len() as u16).min(6) + 1;
    let [segs_a, dialog_a] = Layout::vertical([Constraint::Length(seg_h + 1), Constraint::Min(3)]).areas(body);
    let mut lines: Vec<Line> = d
        .segs
        .iter()
        .take(6)
        .enumerate()
        .map(|(i, g)| {
            Line::from(vec![
                Span::styled(format!("{}. {} ", i + 1, g.agent), bold()),
                Span::raw(format!(
                    "{} effort {}  {} turns{}",
                    g.model.as_deref().unwrap_or("?"),
                    g.effort.as_deref().unwrap_or("?"),
                    g.turns,
                    if g.origin == "transferred" { "  (transferred)" } else { "" }
                )),
            ])
        })
        .collect();
    if d.segs.len() > 6 {
        lines.push(Line::styled(format!("… {} more segments", d.segs.len() - 6), dim()));
    }
    lines.push(Line::styled(sizes, dim()));
    f.render_widget(Paragraph::new(lines), segs_a);

    let block = Block::default()
        .borders(Borders::TOP)
        .title(Span::styled(if d.show_tools { " dialog (tool outputs on) " } else { " dialog " }, bold()));
    let inner = block.inner(dialog_a);
    f.render_widget(block, dialog_a);
    d.view_h = inner.height as usize;
    d.ensure_lines(inner.width as usize);
    d.scroll = d.scroll.min(d.lines.len().saturating_sub(d.view_h));
    let shown: Vec<Line> = d
        .lines
        .iter()
        .skip(d.scroll)
        .take(d.view_h)
        .map(|l| match l.kind {
            LineKind::Head => Line::styled(l.text.clone(), bold()),
            LineKind::Text => Line::raw(l.text.clone()),
            LineKind::Marker | LineKind::Output => Line::styled(l.text.clone(), dim()),
        })
        .collect();
    f.render_widget(Paragraph::new(shown), inner);
    if d.lines.len() > d.view_h {
        let pct = d.scroll * 100 / (d.lines.len() - d.view_h);
        let r = Rect { x: dialog_a.x, y: dialog_a.y, width: dialog_a.width, height: 1 };
        f.render_widget(Paragraph::new(Line::styled(format!("{pct}% "), dim())).alignment(Alignment::Right), r);
    }
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

fn field<'a>(label: &str, value: String, active: bool, text: bool) -> Line<'a> {
    let mark = if active { "> " } else { "  " };
    let v = match (text, active) {
        (true, true) => format!("{value}▏"),
        (true, false) => value,
        _ => format!("‹ {value} ›"),
    };
    Line::from(vec![
        Span::styled(format!("{mark}{label:<8}"), if active { bold() } else { dim() }),
        Span::styled(v, if active { rev() } else { Style::default() }),
    ])
}

fn draw_dialog(f: &mut Frame, d: &Dialog, app: &App) {
    let area = f.area();
    let (title, lines, w, h): (String, Vec<Line>, u16, u16) = match d {
        Dialog::Help => (
            "help".into(),
            [
                "↑↓ / jk   move              g / G   top / bottom",
                "enter     continue in the last agent",
                "t         continue in another agent (transfer dialog)",
                "n         new session            /   live full-text search",
                "f         filter: all / claude / codex / current dir",
                "A or tab  views: active / archived / hidden / trashed",
                "v         detail (o tool outputs, enter / t as in the list)",
                "a / r     archive / reopen (r also restores trashed files",
                "          and shows a hidden session for good)",
                "d         delete: trash the session (optionally native files)",
                "m         attach a segment to another session",
                "R         re-index    q  quit    esc  back / close",
            ]
            .iter()
            .map(|s| Line::raw(*s))
            .collect(),
            66,
            14,
        ),
        Dialog::New(n) => {
            let mut v = vec![
                field("agent", n.agent.to_string(), n.field == 0, false),
                field("model", n.model.cur().to_string(), n.field == 1, false),
                field("effort", n.effort.cur().to_string(), n.field == 2, false),
                field("cwd", n.cwd.clone(), n.field == 3, true),
                field("title", n.title.clone(), n.field == 4, true),
                Line::raw(""),
                Line::styled("tab/↑↓ field   ←→ change   enter start   esc cancel", dim()),
            ];
            if let Some(e) = &n.error {
                v.push(Line::styled(e.clone(), Style::default().fg(Color::Red)));
            }
            ("new session".into(), v, 72, 11)
        }
        Dialog::Transfer(t) => {
            let cap = match (t.editing.as_ref(), t.cap) {
                (Some(b), _) => format!("{b}▏  (enter apply, esc cancel)"),
                (None, Some(c)) => format!("{c} (override)"),
                (None, None) => format!("{} (config max_tokens)", t.cap_default),
            };
            let mut v = vec![
                Line::styled(format!("{}  [{}]", truncate(&t.title, 50), t.last_agent), dim()),
                field("agent", t.target.to_string(), t.field == 0, false),
                field("model", t.model.cur().to_string(), t.field == 1, false),
                field("effort", t.effort.cur().to_string(), t.field == 2, false),
                field("mode", t.mode.cur().to_string(), t.field == 3, false),
                Line::from(vec![Span::styled("  cap     ", dim()), Span::raw(cap)]),
                Line::raw(""),
            ];
            match &t.preview {
                Ok(p) => v.extend(p.text().lines().map(|l| Line::raw(l.to_string()))),
                Err(e) => v.push(Line::styled(format!("preview failed: {e}"), Style::default().fg(Color::Red))),
            }
            v.push(Line::raw(""));
            v.push(Line::styled("tab/↑↓ field  ←→ change  e edit budget cap  enter transfer  esc cancel", dim()));
            ("transfer".into(), v, 96, 22)
        }
        Dialog::Delete(x) => {
            let mut v = vec![Line::styled(format!("Move session \"{}\" to the trash?", truncate(&x.title, 50)), bold())];
            if x.native {
                v.push(Line::styled("ALSO MOVE NATIVE TRANSCRIPT FILES", bold()));
                v.extend(x.warning.iter().map(|l| Line::raw(l.clone())));
                v.push(Line::raw(""));
                v.push(Line::from(vec![Span::raw("Type yes to confirm: "), Span::styled(format!("{}▏", x.typed), rev())]));
                v.push(Line::styled("enter confirm (only after typing yes)   tab frag record only   esc cancel", dim()));
            } else {
                v.push(Line::raw("Only the frag record is trashed; native transcripts stay untouched."));
                v.push(Line::raw(format!("It can be restored with r; the trash is purged after {} days.", app.ctx.cfg.trash.purge_after_days)));
                v.push(Line::raw(""));
                v.push(Line::styled("enter / y trash   tab also move native files   esc cancel", dim()));
            }
            ("delete".into(), v, 100, if x.native { 11 + x.files.len() as u16 } else { 8 })
        }
        Dialog::Pick(p) => {
            let mut v = Vec::new();
            match p.stage {
                PickStage::Segment => {
                    v.push(Line::styled("Which segment to move?", bold()));
                    for (i, s) in p.segs.iter().enumerate() {
                        let t = format!("{}. {} {} ({} turns)", i + 1, s.agent, s.model.as_deref().unwrap_or("?"), s.turns);
                        v.push(if i == p.seg_sel { Line::styled(t, rev()) } else { Line::raw(t) });
                    }
                }
                PickStage::Target => {
                    v.push(Line::styled("Attach to which session?", bold()));
                    let first = p.sel.saturating_sub(10);
                    for (i, s) in p.targets.iter().enumerate().skip(first).take(12) {
                        let t = format!("{} [{}] {}", truncate(&s.title, 50), chain_str(&s.chain), home_rel(&app.ctx.paths, &s.cwd));
                        v.push(if i == p.sel { Line::styled(t, rev()) } else { Line::raw(t) });
                    }
                }
            }
            v.push(Line::styled("↑↓ move   enter select   esc cancel", dim()));
            ("attach segment".into(), v, 90, 17)
        }
    };
    let r = centered(area, w, h);
    f.render_widget(Clear, r);
    let block = Block::default().borders(Borders::ALL).title(Span::styled(format!(" {title} "), bold()));
    f.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), r);
}
