use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, layout::Rect, style::Style, text::{Line, Span}};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Debug, Default)]
pub struct Input {
    text: String,
    cursor: usize,
    // Prefix width at the last layout, before the horizontally scrolling value.
    prefix: std::cell::Cell<usize>,
    /// A message: line breaks and tabs stay, at any length; several lines show as one, shortened.
    whole: bool,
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
    pub(super) fn whole() -> Self { Self { whole: true, ..Self::default() } }

    fn folded(&self) -> bool { self.whole && self.text.contains('\n') }

    pub(super) fn place(&mut self, at: usize) {
        if at <= self.text.len() && self.text.is_char_boundary(at) { self.cursor = at; }
    }

    /// The rendered cursor anchors the visible slice, including horizontal scrolling.
    pub(super) fn mouse_line(&self, area: Rect, cursor: usize) {
        self.map_line(area, cursor, super::mouse::Target::Text);
    }

    pub(super) fn map_line(&self, area: Rect, cursor: usize, target: impl Fn(usize) -> super::mouse::Target) {
        use super::mouse::{hit, part};
        if self.folded() { return; }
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

    #[cfg(test)]
    pub fn set(&mut self, text: &str) {
        self.clear();
        self.text = text.into();
        self.cursor = self.text.len();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub fn before_cursor(&self) -> &str { &self.text[..self.cursor] }

    /// The edit can join clusters across either edge (e.g. inserting a ZWJ).
    pub fn replace(&mut self, range: std::ops::Range<usize>, text: &str) -> bool {
        let limit = if self.whole { usize::MAX } else { 16_000 };
        let room = limit.saturating_sub(self.text.len() - range.len());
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

    pub fn paste(&mut self, text: &str) -> bool {
        let text = text.replace("\r\n", "\n");
        let text: String = text.chars().filter_map(|c| match c {
            '\n' | '\r' if self.whole => Some('\n'),
            '\t' if self.whole => Some('\t'),
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        }).collect();
        self.replace(self.cursor..self.cursor, &text)
    }

    pub fn key_line(&mut self, key: KeyEvent) -> bool {
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let previous = || self.before_cursor().grapheme_indices(true).next_back().map_or(0, |(i, _)| i);
        let next = || self.cursor + self.text[self.cursor..].graphemes(true).next().map_or(0, str::len);
        let word_left = || self.text.unicode_word_indices().take_while(|(i, _)| *i < self.cursor).last().map_or(0, |(i, _)| i);
        let word_right = || self.text.unicode_word_indices().map(|(i, word)| i + word.len())
            .find(|&end| end > self.cursor).unwrap_or(self.text.len());
        let home = || self.before_cursor().rfind('\n').map_or(0, |i| i + 1);
        match key.code {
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
        if self.folded() {
            let count = format!("… ({} lines)", self.text.lines().count());
            let first = self.text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
            let mut value = String::new();
            for g in first.graphemes(true).map(printable) {
                if value.width() + g.width() + count.width() + 1 > room { break; }
                value.push_str(g);
            }
            value.push_str(&count);
            let end = value.width();
            prefix.spans.push(Span::styled(value, style));
            return (prefix, Some(left + end.min(room.saturating_sub(1))));
        }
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

pub(super) fn printable(grapheme: &str) -> &str {
    if grapheme.chars().any(char::is_control) { " " } else { grapheme }
}

pub(super) fn place_cursor(frame: &mut Frame, area: Rect, column: Option<usize>, row: usize) {
    if let Some(column) = column
        && column < usize::from(area.width) && row < usize::from(area.height)
    {
        frame.set_cursor_position((area.x + column as u16, area.y + row as u16));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend, layout::Position, widgets::Paragraph};

    #[test]
    fn editing_moves_and_deletes_by_grapheme_and_word() {
        let mut input: Input = "a\u{301} 界 👩\u{200d}💻 tail".into();
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        input.key_line(key(KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(input.before_cursor(), "a\u{301} 界 👩\u{200d}💻 ");
        input.key_line(key(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(input.text(), "a\u{301} tail");
        input.key_line(key(KeyCode::Home, KeyModifiers::NONE));
        input.key_line(key(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(input.before_cursor(), "a\u{301}");
        input.key_line(key(KeyCode::Delete, KeyModifiers::NONE));
        input.key_line(key(KeyCode::Char('f'), KeyModifiers::ALT));
        assert_eq!(input.before_cursor(), "a\u{301}tail");
        input.key_line(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(input.is_empty());
        input.paste("👩\u{200d}💻\r\n界");
        input.key_line(key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(input.text(), "👩\u{200d}💻 ");
        input.key_line(key(KeyCode::Left, KeyModifiers::NONE));
        input.key_line(key(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(input.text(), " ");
    }

    #[test]
    fn cursor_uses_cells_in_scrolled_text() -> anyhow::Result<()> {
        let mut terminal = Terminal::new(TestBackend::new(8, 2))?;
        let input: Input = "23456789界e\u{301}".into();
        terminal.draw(|frame| {
            let area = frame.area();
            let (line, x) = input.line(Line::raw("> "), 8, Style::default(), true);
            assert!(line.to_string().ends_with("界e\u{301}"));
            frame.render_widget(Paragraph::new(line), area);
            place_cursor(frame, area, x, 0);
        })?;
        assert_eq!(terminal.get_cursor_position()?, Position::new(7, 0));
        Ok(())
    }
}
