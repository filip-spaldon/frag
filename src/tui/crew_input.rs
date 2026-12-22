//! The line of the crew window: a message over several rows.

use super::input::{Input, place_cursor, printable};
use super::mouse::{self, Target};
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
        let mut rows = vec![String::new()];
        let mut column = 0;
        let mut cursor = None;
        let mut positions = Vec::new();
        for (index, g) in input.text().grapheme_indices(true) {
            let shown = printable(g);
            let (shown, size) = if shown.width() > width { ("…", 1) } else { (shown, shown.width()) };
            if column + if g == "\n" { 0 } else { size } > width {
                rows.push(String::new());
                column = 0;
            }
            if index == at { cursor = Some((column, rows.len() - 1)); }
            positions.push((rows.len() - 1, column, index));
            if g == "\n" {
                rows.push(String::new());
                column = 0;
            } else {
                rows.last_mut().unwrap().push_str(shown);
                column += size;
            }
        }
        // The cursor behind the text needs a cell, also one at the end of a full row.
        if column == width { rows.push(String::new()); column = 0; }
        let mut cursor = cursor.unwrap_or((column, rows.len() - 1));
        if cursor.0 == width { cursor = (0, cursor.1 + 1); }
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
}
