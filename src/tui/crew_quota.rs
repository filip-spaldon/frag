//! The live quota windows of the agents, as the Crew pane, the New session dialog and the
//! pickers show them. A line that does not fit loses whole parts, never half a value.

use super::{theme, ui};
use crate::{live::{State, Window}, model::AgentKind};
use ratatui::{style::Style, text::{Line, Span}};

/// The quota of every enabled agent, from the live service.
pub(super) type Quotas = Vec<(AgentKind, State<Vec<Window>>)>;

/// What a line shows besides label, percentage and age.
#[derive(Clone, Copy)]
struct Parts { bar: usize, reset: bool, both: bool, age: bool }

const PLAIN: Parts = Parts { bar: 0, reset: false, both: true, age: true };
/// From the most to the least: bars go first, then the reset times, then the less used window.
const FITS: [Parts; 9] = [
    Parts { bar: 8, reset: true, ..PLAIN }, Parts { bar: 7, reset: true, ..PLAIN },
    Parts { bar: 6, reset: true, ..PLAIN }, Parts { bar: 5, reset: true, ..PLAIN },
    Parts { bar: 4, reset: true, ..PLAIN }, Parts { reset: true, ..PLAIN }, PLAIN,
    Parts { both: false, ..PLAIN }, Parts { both: false, age: false, ..PLAIN },
];
/// Cells of the longest usual age (`40s`), so a line does not change its parts with every tick.
const AGE: usize = 3;

fn width(spans: &[Span]) -> usize { spans.iter().map(Span::width).sum() }

fn bar(used: f64, cells: usize) -> [Span<'static>; 2] {
    // The look of the Usage view. Only an untouched window is empty, and only an exhausted one is full.
    let filled = if used <= 0.0 { 0 } else if used >= 1.0 { cells }
        else { ((used * cells as f64).round() as usize).clamp(1.min(cells), cells.saturating_sub(1)) };
    let empty = if theme::colored() { "█" } else { "░" };
    [Span::styled("█".repeat(filled), theme::quota(used)), Span::styled(empty.repeat(cells - filled), theme::track())]
}

fn used_style(used: f64) -> Style { if used < 0.75 { theme::plain() } else { theme::quota(used) } }

fn percent(used: f64, digits: usize) -> Span<'static> { Span::styled(format!(" {:>digits$.0}%", used * 100.0), used_style(used)) }

/// `5h ███░░░░░  37% 2h10m  7d █████░░░  66% Tue  4m`. The age is that of the oldest value shown.
fn windows_line(windows: &[Window], parts: Parts, resets: [usize; 2]) -> Vec<Span<'static>> {
    let fullest = (0..windows.len()).max_by(|&a, &b| {
        let used = |i: usize| *windows[i].used.as_ref().unwrap_or(&-1.0);
        used(a).total_cmp(&used(b))
    });
    let mut spans = Vec::new();
    let mut shown = Vec::new();
    for (i, window) in windows.iter().enumerate().filter(|(i, _)| parts.both || Some(*i) == fullest) {
        if !spans.is_empty() { spans.push(Span::raw("  ")); }
        spans.push(Span::raw(window.label.clone()));
        match &window.used {
            Ok(used) => {
                if parts.bar > 0 { spans.push(Span::raw(" ")); spans.extend(bar(*used, parts.bar)); }
                spans.push(percent(*used, if parts.reset { 3 } else { 2 }));
                if parts.reset && resets[i.min(1)] > 0 {
                    spans.push(Span::styled(format!(" {:<1$}", window.reset, resets[i.min(1)]), theme::dim()));
                }
                shown.push(window);
            }
            Err(_) => spans.push(Span::styled(" unavailable", theme::dim())),
        }
    }
    if parts.age && let Some(oldest) = shown.iter().max_by_key(|window| window.age_ms) {
        let age = crate::usage::format_age(oldest.age_ms);
        spans.push(Span::styled(if parts.reset { format!(" {age:>AGE$}") } else { format!(" · {age:<AGE$}") }, theme::dim()));
    }
    spans
}

/// The windows of one agent for a list row, as much as `room` holds.
pub(super) fn short(agent: AgentKind, quotas: &Quotas, room: usize) -> Vec<Span<'static>> {
    let dim = |text: &str| if Span::raw(text).width() <= room { vec![Span::styled(text.to_owned(), theme::dim())] } else { Vec::new() };
    match quotas.iter().find(|(kind, _)| *kind == agent).map(|(_, state)| state) {
        Some(State::Ready(windows, _)) if windows.is_empty() => dim("no limits"),
        Some(State::Ready(windows, _)) => FITS[6..].iter().map(|parts| windows_line(windows, *parts, [0; 2]))
            .find(|spans| width(spans) <= room).unwrap_or_default(),
        Some(State::Loading) => dim("…"),
        _ => dim("unavailable"),
    }
}

/// Everything known about the quota of one agent, for the details of a picker.
pub(super) fn details(agent: AgentKind, quotas: &Quotas) -> Vec<Line<'static>> {
    match quotas.iter().find(|(kind, _)| *kind == agent).map(|(_, state)| state) {
        Some(State::Ready(windows, _)) => windows.iter().map(|window| tall_line(window, usize::MAX, label_width(windows))).collect(),
        Some(State::Unavailable(reason)) => vec![Line::styled(format!("quota unavailable · {reason}"), theme::dim())],
        _ => Vec::new(),
    }
}

fn label_width(windows: &[Window]) -> usize { windows.iter().map(|window| window.label.len()).max().unwrap_or(0) }

/// `5h ███░░░░░  37%  resets 2h10m      4m`, the age at the end of `room`.
fn tall_line(window: &Window, room: usize, label: usize) -> Line<'static> {
    let mut spans = vec![Span::raw(format!("{:<label$} ", window.label))];
    let used = match &window.used {
        Ok(used) => *used,
        Err(reason) => {
            spans.push(Span::styled(format!("unavailable · {reason}"), theme::dim()));
            return Line::from(spans);
        }
    };
    spans.extend(bar(used, 8));
    spans.push(percent(used, 3));
    if !window.reset.is_empty() { spans.push(Span::styled(format!("  resets {}", window.reset), theme::dim())); }
    let age = crate::usage::format_age(window.age_ms);
    let pad = if room == usize::MAX { 2 } else { room.saturating_sub(width(&spans) + Span::raw(&age).width()).max(2) };
    spans.push(Span::styled(format!("{}{age}", " ".repeat(pad)), theme::dim()));
    Line::from(spans)
}

/// Keep all three Agy windows, wrapping between values when unavailable markers need more space.
fn compact_agy(windows: &[Window], inner: usize) -> Vec<Vec<Span<'static>>> {
    let mut lines = Vec::new();
    let mut start = 0;
    while start < windows.len() {
        let mut end = windows.len();
        loop {
            let spans = windows_line(&windows[start..end], PLAIN, [0; 2]);
            if width(&spans) <= inner || end == start + 1 {
                lines.push(spans);
                start = end;
                break;
            }
            end -= 1;
        }
    }
    lines
}

/// One line per window when tall, otherwise one per agent plus any Agy continuation lines.
pub(super) fn table(agents: &[AgentKind], quotas: &Quotas, room: usize, height: usize) -> (Vec<Line<'static>>, &'static str) {
    let rows = quotas.iter().filter(|(agent, _)| agents.contains(agent)).collect::<Vec<_>>();
    let inner = room.saturating_sub(3);
    let lead = |agent: &AgentKind| theme::agent_codes(&[*agent]).into_iter().chain([Span::raw(" ")]).collect::<Vec<_>>();
    let labels = rows.iter().filter_map(|(_, state)| if let State::Ready(windows, _) = state { Some(label_width(windows)) } else { None })
        .max().unwrap_or(0);
    let mut tall = Vec::new();
    for (agent, state) in &rows {
        let lines = match state {
            State::Loading => vec![Line::styled("…", theme::dim())],
            State::Unavailable(reason) => vec![Line::styled(format!("unavailable · {reason}"), theme::dim())],
            State::Ready(windows, _) if windows.is_empty() => vec![Line::styled("no limits", theme::dim())],
            State::Ready(windows, _) => windows.iter().map(|window| tall_line(window, inner, labels)).collect(),
        };
        for (i, line) in lines.iter().flat_map(|line| ui::wrap_line(line, inner)).enumerate() {
            let mut spans = if i == 0 { lead(agent) } else { vec![Span::raw("   ")] };
            spans.extend(line.spans);
            tall.push(Line::from(spans));
        }
    }
    let has_values = rows.iter().any(|(_, state)| matches!(state, State::Ready(windows, _) if !windows.is_empty()));
    let legend = |reset| if !has_values { "" } else if reset { "used · resets · age" } else { "used · age" };
    if tall.len() <= height && inner >= 36 { return (tall, legend(true)); }

    let windows = |state: &State<Vec<Window>>| match state { State::Ready(windows, _) => windows.clone(), _ => Vec::new() };
    let resets = [0, 1].map(|i| rows.iter().filter_map(|(_, state)| windows(state).get(i).map(|window| window.reset.len())).max().unwrap_or(0));
    let fixed = |agent: AgentKind, state: &State<Vec<Window>>| agent == AgentKind::Agy
        && matches!(state, State::Ready(windows, _) if windows.len() == 3);
    let parts = FITS.into_iter().find(|parts| rows.iter().all(|(agent, state)| fixed(*agent, state) || width(&windows_line(&windows(state), *parts, resets)) <= inner))
        .unwrap_or(FITS[FITS.len() - 1]);
    let mut lines = Vec::new();
    let mut reset = false;
    for (agent, state) in rows {
        if fixed(*agent, state) {
            for (i, row) in compact_agy(&windows(state), inner).into_iter().enumerate() {
                let mut spans = if i == 0 { lead(agent) } else { vec![Span::raw("   ")] };
                spans.extend(row);
                lines.push(Line::from(spans));
            }
            continue;
        }
        reset |= parts.reset;
        let mut spans = lead(agent);
        spans.extend(match state {
            State::Ready(windows, _) if !windows.is_empty() => windows_line(windows, parts, resets),
            State::Unavailable(reason) => {
                let full = format!("unavailable · {reason}");
                vec![Span::styled(if Span::raw(&full).width() <= inner { full } else { "unavailable".into() }, theme::dim())]
            }
            _ => short(*agent, quotas, inner),
        });
        lines.push(Line::from(spans));
    }
    (lines, legend(reset))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A value received now: 5h and 7d with their reset times.
    pub(in crate::tui) fn ready(five: f64, seven: f64) -> State<Vec<Window>> {
        let window = |label: &str, used, reset: &str| Window { label: label.into(), used: Ok(used), reset: reset.into(), age_ms: 0 };
        State::Ready(vec![window("5h", five, "2h10m"), window("7d", seven, "Tue")], 0)
    }

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|line| {
            let mut text = String::new();
            for span in &line.spans {
                if theme::colored() && span.style == theme::track() {
                    text.push_str(&span.content.replace('█', "░"));
                } else {
                    text.push_str(&span.content);
                }
            }
            text.trim_end().to_owned()
        }).collect()
    }

    #[test]
    fn quota_bar_separates_used_and_remaining_cells() {
        for (used, cells) in [(0.0, 0), (0.01, 1), (0.37, 3), (0.8, 6), (0.99, 7), (1.0, 8)] {
            let [fill, track] = bar(used, 8);
            assert_eq!(fill, Span::styled("█".repeat(cells), theme::quota(used)));
            let empty = if theme::colored() { "█" } else { "░" };
            assert_eq!(track, Span::styled(empty.repeat(8 - cells), theme::track()));
        }
    }

    #[test]
    fn a_narrow_table_drops_bars_then_resets_then_the_less_used_window() {
        let mut quotas = vec![(AgentKind::Claude, ready(0.37, 0.66)), (AgentKind::Codex, ready(0.8, 0.12))];
        let State::Ready(windows, _) = &mut quotas[0].1 else { unreachable!() };
        windows[1].age_ms = 4 * 60_000;
        let agents = [AgentKind::Claude, AgentKind::Codex];
        let first = |room, height| text(&table(&agents, &quotas, room, height).0)[0].clone();
        assert_eq!(text(&table(&agents, &quotas, 43, 4).0), [
            "CL 5h ███░░░░░  37%  resets 2h10m       now", "   7d █████░░░  66%  resets Tue          4m",
            "CX 5h ██████░░  80%  resets 2h10m       now", "   7d █░░░░░░░  12%  resets Tue         now"]);
        assert_eq!(first(60, 2), "CL 5h ███░░░░░  37% 2h10m  7d █████░░░  66% Tue  4m");
        assert_eq!(first(43, 2), "CL 5h █░░░  37% 2h10m  7d ███░  66% Tue  4m");
        assert_eq!(first(42, 2), "CL 5h  37% 2h10m  7d  66% Tue  4m");
        assert_eq!(first(30, 2), "CL 5h 37%  7d 66% · 4m");
        assert_eq!(first(20, 2), "CL 7d 66% · 4m");
        assert_eq!(table(&agents, &quotas, 30, 2).1, "used · age");
        for room in 0..60 {
            for line in table(&agents, &quotas, room, 2).0 { assert!(line.width() <= room.max(10), "{room}: {line}"); }
        }
    }

    #[test]
    fn missing_values_say_why_and_a_missing_window_is_left_out() {
        let weekly = |used| State::Ready(vec![Window { label: "7d".into(), used, reset: String::new(), age_ms: 0 }], 0);
        let quotas = vec![(AgentKind::Claude, State::Unavailable("rate limited (429)".into())),
            (AgentKind::Codex, weekly(Ok(0.2))), (AgentKind::Agy, weekly(Err("agy /usage timeout".into())))];
        let show = |height| text(&table(&AgentKind::ALL, &quotas, 43, height).0);
        assert_eq!(show(3), ["CL unavailable · rate limited (429)", "CX 7d ██░░░░░░  20%                     now",
            "AG 7d unavailable · agy /usage timeout"]);
        assert_eq!(show(2)[2], "AG 7d unavailable");
        assert_eq!(text(&table(&[AgentKind::Agy], &quotas, 43, 3).0).len(), 1, "only the agents of the crew");
        assert!(short(AgentKind::Codex, &quotas, 5).is_empty() && short(AgentKind::Codex, &Vec::new(), 11)[0].content == "unavailable");
    }

    #[test]
    fn agy_keeps_three_windows_in_tall_compact_and_wrapped_rows() {
        let State::Ready(mut windows, _) = ready(0.0, 0.72) else { unreachable!() };
        windows.push(Window { label: "3P 7d".into(), used: Ok(0.52), reset: "Tue".into(), age_ms: 240_000 });
        let agents = [AgentKind::Agy];
        for (room, height) in [(50, 3), (43, 1), (24, 3)] {
            let quotas = vec![(AgentKind::Agy, State::Ready(windows.clone(), 0))];
            let lines = table(&agents, &quotas, room, height).0;
            assert!(lines.len() <= height && lines.iter().all(|l| l.width() <= room));
            let out = text(&lines).join(" ");
            for value in ["AG 5h", " 0%", "7d", "72%", "3P 7d", "52%", "4m"] { assert!(out.contains(value), "{out}"); }
        }
        for w in &mut windows { w.used = Err("missing".into()); }
        let quotas = vec![(AgentKind::Agy, State::Ready(windows, 0))];
        let lines = table(&agents, &quotas, 43, 2).0;
        assert_eq!(text(&lines), ["AG 5h unavailable  7d unavailable", "   3P 7d unavailable"]);
    }

    #[test]
    fn a_quota_is_yellow_from_75_and_red_from_90() {
        for (used, style) in [(0.74, theme::ok()), (0.75, theme::warn()), (0.89, theme::warn()), (0.9, theme::err())] {
            assert_eq!(theme::quota(used), style);
        }
        assert_eq!(used_style(0.74), theme::plain());
    }
}
