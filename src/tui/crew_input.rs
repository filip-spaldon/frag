use crate::crew::model::Role;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, layout::Rect, style::Style, text::{Line, Span}, widgets::Paragraph};
use std::collections::VecDeque;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Debug, Default)]
pub struct Input {
    text: String,
    cursor: usize,
    history: VecDeque<String>,
    history_at: Option<usize>,
    draft: String,
    // Prefix width at the last layout, before the horizontally scrolling value.
    prefix: std::cell::Cell<usize>,
}

impl From<&str> for Input {
    fn from(text: &str) -> Self { text.to_owned().into() }
}

impl From<String> for Input {
    fn from(text: String) -> Self { Self { cursor: text.len(), text, ..Self::default() } }
}

impl std::ops::Deref for Input {
    type Target = str;

    fn deref(&self) -> &str { self.text() }
}

impl Input {
    pub(super) fn place(&mut self, at: usize) {
        if at <= self.text.len() && self.text.is_char_boundary(at) { self.cursor = at; }
    }

    /// The rendered cursor anchors the visible slice, including horizontal scrolling.
    pub(super) fn mouse_line(&self, area: Rect, cursor: usize) {
        self.map_line(area, cursor, super::mouse::Target::Text);
    }

    pub(super) fn map_line(&self, area: Rect, cursor: usize, target: impl Fn(usize) -> super::mouse::Target) {
        use super::mouse::{hit, part};
        let cells = super::ui::grapheme_cells(&self.text);
        let before: usize = cells.iter().take_while(|(i, _)| *i < self.cursor).map(|(_, w)| w).sum();
        let mut x = cursor as isize - before as isize;
        let mut doc = super::selection::Document::default();
        let left = self.prefix.get();
        doc.push(x - left as isize, &self.text, false);
        let value = part(area, left, area.width.into());
        super::selection::register(super::selection::Region::Input, value, 0, doc.into());
        for (i, w) in cells {
            if x >= area.width as isize { break; }
            if x >= left as isize { hit(part(area, x as usize, w), target(i)); }
            x += w as isize;
        }
        hit(part(area, x.max(0) as usize, area.width.into()), target(self.text.len()));
    }

    pub fn text(&self) -> &str { &self.text }

    pub fn into_text(self) -> String { self.text }

    pub fn set(&mut self, text: &str) {
        self.clear();
        self.text = text.into();
        self.cursor = self.text.len();
    }

    pub fn remember(&mut self) {
        if !self.text.trim().is_empty() && self.history.back() != Some(&self.text) {
            self.history.push_back(self.text.clone());
            if self.history.len() > 100 { self.history.pop_front(); }
        }
        self.clear();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.draft.clear();
        self.history_at = None;
    }

    pub fn before_cursor(&self) -> &str { &self.text[..self.cursor] }

    pub fn complete(&mut self) -> bool {
        let Some(prefix) = self.before_cursor().strip_prefix('@') else { return false };
        if self.cursor != self.text.len() || prefix.chars().any(char::is_whitespace) { return false; }
        let role = Role::ALL.iter().map(ToString::to_string).find(|role| role.starts_with(prefix));
        let Some(role) = role else { return false };
        self.set(&format!("@{role} "));
        true
    }

    /// The edit can join clusters across either edge (e.g. inserting a ZWJ).
    pub fn replace(&mut self, range: std::ops::Range<usize>, text: &str) -> bool {
        let room = 16_000usize.saturating_sub(self.text.len() - range.len());
        let end = text.grapheme_indices(true).map(|(i, g)| i + g.len())
            .take_while(|&end| end <= room).last().unwrap_or(0);
        let text = &text[..end];
        let changed = self.text[range.clone()] != *text;
        self.cursor = range.start + end;
        self.text.replace_range(range, text);
        self.cursor = self.text.grapheme_indices(true).map(|(i, _)| i)
            .find(|&i| i >= self.cursor).unwrap_or(self.text.len());
        changed
    }

    pub fn paste(&mut self, text: &str, multiline: bool) -> bool {
        let text = text.replace("\r\n", "\n");
        let text: String = text.chars().filter_map(|c| match c {
            '\n' if multiline => Some(c),
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        }).collect();
        self.replace(self.cursor..self.cursor, &text)
    }

    pub fn key_line(&mut self, key: KeyEvent) -> bool { self.edit(key, false) }

    pub fn key(&mut self, key: KeyEvent) { self.edit(key, true); }

    fn edit(&mut self, key: KeyEvent, multiline: bool) -> bool {
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let previous = || self.before_cursor().grapheme_indices(true).next_back().map_or(0, |(i, _)| i);
        let next = || self.cursor + self.text[self.cursor..].graphemes(true).next().map_or(0, str::len);
        let word_left = || self.text.unicode_word_indices().take_while(|(i, _)| *i < self.cursor).last().map_or(0, |(i, _)| i);
        let word_right = || self.text.unicode_word_indices().map(|(i, word)| i + word.len())
            .find(|&end| end > self.cursor).unwrap_or(self.text.len());
        let home = || self.before_cursor().rfind('\n').map_or(0, |i| i + 1);
        match key.code {
            KeyCode::Enter if multiline && (alt || key.modifiers.contains(KeyModifiers::SHIFT)) =>
                return self.replace(self.cursor..self.cursor, "\n"),
            KeyCode::Char('?') if multiline && alt => return self.replace(self.cursor..self.cursor, "?"),
            KeyCode::Char('u') if ctrl => return self.replace(home()..self.cursor, ""),
            KeyCode::Char('w') if ctrl => return self.replace(word_left()..self.cursor, ""),
            KeyCode::Backspace if alt => return self.replace(word_left()..self.cursor, ""),
            KeyCode::Backspace => return self.replace(previous()..self.cursor, ""),
            KeyCode::Delete => return self.replace(self.cursor..next(), ""),
            KeyCode::Left if ctrl => self.cursor = word_left(),
            KeyCode::Right if ctrl => self.cursor = word_right(),
            KeyCode::Char('b') if alt => self.cursor = word_left(),
            KeyCode::Char('f') if alt => self.cursor = word_right(),
            KeyCode::Left => self.cursor = previous(),
            KeyCode::Right => self.cursor = next(),
            KeyCode::Home => self.cursor = home(),
            KeyCode::End => self.cursor = self.text[self.cursor..].find('\n').map_or(self.text.len(), |i| self.cursor + i),
            KeyCode::Char(c) if !alt && !ctrl && !c.is_control() =>
                return self.replace(self.cursor..self.cursor, c.encode_utf8(&mut [0; 4])),
            KeyCode::Up if multiline && !self.history.is_empty() => {
                if self.history_at.is_none() { self.draft.clone_from(&self.text); }
                let index = self.history_at.unwrap_or(self.history.len()).saturating_sub(1);
                self.history_at = Some(index);
                self.text.clone_from(&self.history[index]);
                self.cursor = self.text.len();
            }
            KeyCode::Down if multiline && self.history_at.is_some() => {
                self.history_at = self.history_at.map(|i| i + 1).filter(|i| *i < self.history.len());
                self.text.clone_from(self.history_at.map_or(&self.draft, |i| &self.history[i]));
                self.cursor = self.text.len();
            }
            _ => {}
        }
        false
    }

    /// Build a horizontal viewport, reserving a cell for the cursor at the end of the value.
    pub(super) fn line(&self, prefix: Line<'static>, width: usize, style: Style, focused: bool) -> (Line<'static>, Option<usize>) {
        let (line, cursor) = self.layout_line(prefix, width, style, focused);
        (line, cursor.filter(|_| focused))
    }

    pub(super) fn layout_line(&self, mut prefix: Line<'static>, width: usize, style: Style, focused: bool) -> (Line<'static>, Option<usize>) {
        if width == 0 { return (Line::default(), None); }
        if prefix.width() >= width {
            prefix = super::ui::wrap_line(&prefix, width.saturating_sub(1).max(1)).into_iter().next().unwrap_or_default();
            if prefix.width() >= width { prefix = Line::default(); }
        }
        let left = prefix.width();
        self.prefix.set(left);
        let room = width - left;
        let cells = super::ui::grapheme_cells(&self.text);
        let split = cells.partition_point(|(i, _)| *i < self.cursor);
        let mut column = cells[..split].iter().map(|(_, w)| w).sum::<usize>();
        let reserved = if focused { cells.get(split).map_or(1, |(_, w)| *w).clamp(1, room) } else { 0 };
        let mut first = 0;
        while column + reserved > room && first < split {
            column -= cells[first].1;
            first += 1;
        }
        let start = cells.get(first).map_or(self.text.len(), |(i, _)| *i);
        let mut value = String::new();
        let mut used = 0;
        for g in self.text[start..].graphemes(true) {
            let g = printable(g);
            let size = g.width();
            if used + size > room { break; }
            value.push_str(g);
            used += size;
        }
        prefix.spans.push(Span::styled(value, style));
        (prefix, Some(left + column))
    }
}

fn printable(grapheme: &str) -> &str {
    if grapheme.chars().any(char::is_control) { " " } else { grapheme }
}

/// Column and row relative to the input's content area.
pub(super) type Cursor = Option<(usize, usize)>;

pub(super) fn place_cursor(frame: &mut Frame, area: Rect, column: Option<usize>, row: usize) {
    if let Some(column) = column
        && column < usize::from(area.width) && row < usize::from(area.height)
    {
        frame.set_cursor_position((area.x + column as u16, area.y + row as u16));
    }
}

pub(super) struct Wrapped {
    document: std::sync::Arc<super::selection::Document>,
    positions: Vec<(usize, usize, usize)>,
    rows: Vec<Line<'static>>,
    cursor: Option<(usize, usize)>,
}

impl Wrapped {
    pub(super) fn new(input: &Input, prefix: &str, placeholder: &str, width: usize, style: Style, focused: bool) -> Self {
        let width = width.max(1);
        let mut rows = vec![Line::default()];
        let mut column = 0;
        let mut cursor = None;
        let empty = input.is_empty();
        let value = if empty { placeholder } else { input.text() };
        let mut positions = Vec::new();
        let prefix_graphemes = prefix.graphemes(true).map(|g| (g, super::theme::key(), false, None));
        let value_graphemes = value.grapheme_indices(true).map(|(i, g)| (g, style, i == input.cursor, Some(if empty { 0 } else { i })));
        for (g, style, at_cursor, index) in prefix_graphemes.chain(value_graphemes) {
            if g == "\n" {
                if let Some(i) = index { positions.push((rows.len() - 1, column, i)); }
                if focused && at_cursor {
                    cursor = Some(if column == width { (0, rows.len()) } else { (column, rows.len() - 1) });
                }
                rows.push(Line::default());
                column = 0;
                continue;
            }
            let g = printable(g);
            let (g, size) = if g.width() > width { ("…", 1) } else { (g, g.width()) };
            if column + size > width {
                rows.push(Line::default());
                column = 0;
            }
            if focused && at_cursor {
                cursor = Some(if column == width { (0, rows.len()) } else { (column, rows.len() - 1) });
            }
            if let Some(i) = index { positions.push((rows.len() - 1, column, i)); }
            rows.last_mut().unwrap().spans.push(Span::styled(g.to_owned(), style));
            column += size;
        }
        if focused && cursor.is_none() {
            if column == width { rows.push(Line::default()); column = 0; }
            cursor = Some((column, rows.len() - 1));
        }
        if cursor.is_some_and(|(_, row)| row == rows.len()) { rows.push(Line::default()); }
        positions.push((rows.len() - 1, column, input.len()));
        let mut document = super::selection::Document::default();
        if !empty {
            let mut starts = positions.iter().peekable();
            for row in 0..rows.len() {
                let Some(&&(_, x, start)) = starts.peek().filter(|p| p.0 == row) else { document.skip(); continue };
                while starts.peek().is_some_and(|p| p.0 == row) { starts.next(); }
                let end = starts.peek().map_or(input.len(), |p| p.2);
                let text = &input.text()[start..end];
                document.push(x as isize, text.strip_suffix('\n').unwrap_or(text), !text.ends_with('\n'));
            }
        }
        Self { document: document.into(), rows, cursor, positions }
    }

    fn start(&self, height: usize) -> usize {
        let top = self.cursor.map_or(self.rows.len(), |(_, row)| row + 1).saturating_sub(height);
        super::selection::offset(super::selection::Region::Message, top, self.rows.len().saturating_sub(height))
    }

    pub(super) fn controls(&self, area: Rect) {
        use super::{console::Pointer, mouse::{self, Target}};
        let first = self.start(area.height.into());
        super::selection::register(super::selection::Region::Message, area, first, self.document.clone());
        let target = |index| Target::Console(Pointer::Message(index));
        mouse::hit(area, target(0));
        for &(row, column, index) in self.positions.iter().skip_while(|p| p.0 < first)
            .take_while(|p| p.0 < first + area.height as usize)
        {
            // Later graphemes cover the rest of the line, including both cells of wide glyphs.
            mouse::hit(mouse::part(mouse::row(area, row - first), column, area.width.into()), target(index));
        }
    }

    pub(super) fn len(&self) -> usize { self.rows.len() }

    pub(super) fn draw(self, frame: &mut Frame, area: Rect) {
        if area.is_empty() { return; }
        let height = usize::from(area.height);
        let start = self.start(height);
        let lines = self.rows.into_iter().skip(start).take(height).collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(lines), area);
        if let Some((column, row)) = self.cursor.filter(|(_, row)| (start..start + height).contains(row)) {
            place_cursor(frame, area, Some(column), row - start);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend, layout::Position};

    #[test]
    fn editing_moves_and_deletes_by_grapheme_and_word() {
        let mut input: Input = "a\u{301} 界 👩\u{200d}💻 tail".into();
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        input.key(key(KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(input.before_cursor(), "a\u{301} 界 👩\u{200d}💻 ");
        input.key(key(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(input.text(), "a\u{301} tail");
        input.key(key(KeyCode::Home, KeyModifiers::NONE));
        input.key(key(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(input.before_cursor(), "a\u{301}");
        input.key(key(KeyCode::Delete, KeyModifiers::NONE));
        input.key(key(KeyCode::Char('f'), KeyModifiers::ALT));
        assert_eq!(input.before_cursor(), "a\u{301}tail");
        input.key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(input.is_empty());
        input.paste("👩\u{200d}💻\r\n界", false);
        input.key(key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(input.text(), "👩\u{200d}💻 ");
        input.key(key(KeyCode::Left, KeyModifiers::NONE));
        input.key(key(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(input.text(), " ");
    }

    #[test]
    fn cursor_uses_cells_and_follows_wrapped_and_scrolled_text() -> anyhow::Result<()> {
        let mut terminal = Terminal::new(TestBackend::new(8, 2))?;
        let mut input: Input = "23456789界e\u{301}".into();
        terminal.draw(|frame| {
            let area = frame.area();
            let (line, x) = input.line(Line::raw("> "), 8, Style::default(), true);
            assert!(line.to_string().ends_with("界e\u{301}"));
            frame.render_widget(Paragraph::new(line), area);
            place_cursor(frame, area, x, 0);
        })?;
        assert_eq!(terminal.get_cursor_position()?, Position::new(7, 0));
        input.set("12345界e\u{301}\n界a\u{301}");
        let wrapped = Wrapped::new(&input, "> ", "", 8, Style::default(), true);
        assert!(wrapped.len() > 2);
        terminal.draw(|frame| wrapped.draw(frame, frame.area()))?;
        assert_eq!(terminal.get_cursor_position()?, Position::new(3, 1));
        input.set("123456");
        terminal.draw(|frame| Wrapped::new(&input, "> ", "", 8, Style::default(), true).draw(frame, frame.area()))?;
        assert_eq!(terminal.get_cursor_position()?, Position::new(0, 1));
        Ok(())
    }
}
