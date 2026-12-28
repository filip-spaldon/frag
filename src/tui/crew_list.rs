//! A short list above the line of the crew window: its rows, with the chosen one in sight, and below them what it is a list of.

use super::theme::{accent, bold, dim};
use super::ui::head_fit;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::ops::Range;

/// Columns of the mark before each row.
pub(super) const MARK: usize = 3;

/// A row without its mark. An entry can have several.
pub(super) struct Row {
    /// The entry it belongs to.
    pub at: usize,
    pub spans: Vec<Span<'static>>,
    /// Parts of it that are chosen by themselves, with what each stands for.
    pub cells: Vec<(Range<usize>, usize)>,
}

impl Row {
    pub fn of(at: usize, spans: Vec<Span<'static>>) -> Self { Self { at, spans, cells: Vec::new() } }
}

/// The rows that fit: which line shows which row is told by `first`.
pub(super) struct List {
    pub lines: Vec<Line<'static>>,
    pub first: usize,
    /// How many of the lines are rows. The one after them names the list.
    pub rows: usize,
}

/// How the name of an entry reads.
pub(super) fn name(chosen: bool, own: Style) -> Style { if chosen { bold() } else { own } }

pub(super) fn mark(chosen: bool) -> Span<'static> { if chosen { Span::styled(" ❯ ", accent().patch(bold())) } else { Span::raw("   ") } }

/// The dim row that names a list.
pub(super) fn about(text: &str, width: usize) -> Line<'static> { Line::styled(format!("   {}", head_fit(text, width.saturating_sub(MARK + 1))), dim()) }

pub(super) fn list(rows: &[Row], sel: usize, what: &str, width: usize, max: usize) -> List {
    if max == 0 { return List { lines: Vec::new(), first: 0, rows: 0 }; }
    let room = if rows.is_empty() { 0 } else { (max - 1).max(1) };
    let of_chosen = |row: &Row| row.at == sel;
    let end = rows.iter().rposition(of_chosen).map_or(0, |at| at + 1);
    // The first row of the chosen one counts most.
    let first = end.saturating_sub(room).min(rows.iter().position(of_chosen).unwrap_or(0));
    let shown = &rows[first..(first + room).min(rows.len())];
    let mut lines: Vec<Line> = shown.iter().enumerate().map(|(y, row)| {
        let begins = first + y == 0 || rows[first + y - 1].at != row.at;
        let mut spans = vec![mark(of_chosen(row) && begins)];
        spans.extend(row.spans.iter().cloned());
        Line::from(spans)
    }).collect();
    let count = lines.len();
    if max > count {
        let entries = rows.last().map_or(0, |row| row.at + 1);
        let part = shown.first().zip(shown.last()).map(|(from, to)| (from.at + 1, to.at + 1));
        let what = match part { Some((from, to)) if count < rows.len() && from == to => format!("{what} · {from} of {entries}"),
            Some((from, to)) if count < rows.len() => format!("{what} · {from}–{to} of {entries}"),
            _ => what.to_owned() };
        lines.push(about(&what, width));
    }
    List { lines, first, rows: count }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chosen_entry_stays_in_sight_with_all_its_rows() {
        let rows: Vec<Row> = (0..6).flat_map(|at| [Row::of(at, vec![Span::raw(format!("entry {at}"))]), Row::of(at, vec![Span::raw("more")])]).collect();
        let text = |sel, max| list(&rows, sel, "things", 40, max).lines.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(text(0, 5), [" ❯ entry 0", "   more", "   entry 1", "   more", "   things · 1–2 of 6"]);
        assert_eq!(text(5, 5), ["   entry 4", "   more", " ❯ entry 5", "   more", "   things · 5–6 of 6"]);
        assert_eq!(text(3, 2), [" ❯ entry 3", "   things · 4 of 6"]);
        assert_eq!(text(3, 1), [" ❯ entry 3"]);
        assert_eq!(text(5, 20).len(), 13);
        assert!(text(5, 0).is_empty() && list(&[], 0, "nothing", 40, 5).lines.len() == 1);
    }
}
