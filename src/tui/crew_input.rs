//! The line of the crew window: a message over several rows.

use super::input::{Input, place_cursor, printable};
use super::mouse::{self, Target};
use super::role_form;
use super::selection::{self, Document, Region};
use ratatui::{Frame, layout::Rect, text::Line, widgets::Paragraph};
use std::sync::Arc;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) struct Wrapped {
    document: Arc<Document>,
    /// Where each grapheme stands: row, column, byte.
    positions: Vec<(usize, usize, usize)>,
    rows: Vec<Line<'static>>,
    cursor: (usize, usize),
}

impl Wrapped {
    pub(super) fn new(input: &Input, width: usize) -> Self {
        let width = width.max(1);
        let at = input.before_cursor().len();
        let text = input.text();
        let (mut rows, mut cursor, mut positions) = (Vec::new(), None, Vec::new());
        let mut column = 0;
        for (row, (start, end)) in role_form::rows(text, width).into_iter().enumerate() {
            let mut shown_row = String::new();
            column = 0;
            // Its line break, too, has a place.
            let end = if text[end..].starts_with('\n') { end + 1 } else { end };
            for (index, g) in text[start..end].grapheme_indices(true) {
                let shown = printable(g);
                let (shown, size) = if g == "\n" { ("", 0) } else if shown.width() > width { ("…", 1) } else { (shown, shown.width()) };
                if start + index == at { cursor = Some((column.min(width), row)); }
                positions.push((row, column.min(width), start + index));
                // A space without room stands behind the row.
                if column + size <= width { shown_row.push_str(shown); }
                column += size;
            }
            rows.push(shown_row);
        }
        // The cursor behind the text needs a cell, also one at the end of a full row.
        if column >= width { rows.push(String::new()); column = 0; }
        let cursor = cursor.unwrap_or((column, rows.len() - 1));
        positions.push((rows.len() - 1, column, input.len()));
        let mut document = Document::default();
        for row in 0..rows.len() {
            let first = positions.partition_point(|p| p.0 < row);
            let next = positions.partition_point(|p| p.0 <= row);
            let Some(&(_, x, start)) = positions.get(first).filter(|_| first < next) else { document.skip(); continue };
            let text = &input.text()[start..positions.get(next).map_or(input.len(), |p| p.2)];
            document.push(x as isize, text.strip_suffix('\n').unwrap_or(text), !text.ends_with('\n'));
        }
        Self { document: document.into(), positions, rows: rows.into_iter().map(Line::raw).collect(), cursor }
    }

    pub(super) fn len(&self) -> usize { self.rows.len() }

    pub(super) fn draw(self, frame: &mut Frame, area: Rect, focused: bool) {
        let height = usize::from(area.height);
        let first = selection::offset(Region::Message, (self.cursor.1 + 1).saturating_sub(height), self.rows.len().saturating_sub(height));
        selection::register(Region::Message, area, first, self.document);
        mouse::hit(area, Target::Text(0));
        for &(row, column, index) in self.positions.iter().filter(|p| (first..first + height).contains(&p.0)) {
            // Later graphemes cover the rest of the line, including both cells of wide glyphs.
            mouse::hit(mouse::part(mouse::row(area, row - first), column, area.width.into()), Target::Text(index));
        }
        frame.render_widget(Paragraph::new(self.rows.into_iter().skip(first).take(height).collect::<Vec<_>>()), area);
        if focused && (first..first + height).contains(&self.cursor.1) { place_cursor(frame, area, Some(self.cursor.0), self.cursor.1 - first); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend, layout::Position};

    #[test]
    fn the_cursor_follows_wrapped_text() {
        let mut terminal = Terminal::new(TestBackend::new(6, 2)).unwrap();
        let mut at = |text: &str| {
            let mut input = Input::whole();
            input.paste(text);
            let wrapped = Wrapped::new(&input, 6);
            let rows = wrapped.len();
            terminal.draw(|frame| wrapped.draw(frame, frame.area(), true)).unwrap();
            (rows, terminal.get_cursor_position().unwrap())
        };
        assert_eq!(at(""), (1, Position::new(0, 0)));
        assert_eq!(at("12345界e\u{301}\n界a\u{301}"), (3, Position::new(3, 1)));
        assert_eq!(at("123456"), (2, Position::new(0, 1)));
        assert_eq!(at("123456\n"), (2, Position::new(0, 1)));
    }

    #[test]
    fn words_stay_whole_and_no_row_begins_with_a_space() {
        let rows = |text: &str, width: usize| {
            let mut input = Input::whole();
            input.paste(text);
            Wrapped::new(&input, width).rows.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        assert_eq!(rows("po slovensky, hlavne syntax", 13), ["po slovensky,", "hlavne syntax", ""]);
        assert_eq!(rows("po slovensky, hlavne", 15), ["po slovensky, ", "hlavne"]);
        assert_eq!(rows("jeden\n  dva tri", 7), ["jeden", "  dva ", "tri"], "what the user indents stays");
        assert_eq!(rows("a 123456789", 6), ["a ", "123456", "789"], "a word longer than a row is cut");
        assert_eq!(rows("abc   def", 4), ["abc ", "def"]);
        // Each letter has one place, in its order.
        let mut input = Input::whole();
        input.paste("po slovensky,  hlavne\nsyntax");
        let wrapped = Wrapped::new(&input, 13);
        assert_eq!(wrapped.positions.iter().map(|place| place.2).collect::<Vec<_>>(), (0..=input.len()).collect::<Vec<_>>());
        assert!(wrapped.positions.is_sorted_by_key(|place| (place.0, place.1)) && wrapped.positions.iter().all(|place| place.1 <= 13));
    }
}
