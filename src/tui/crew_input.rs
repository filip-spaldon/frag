use crate::crew::model::Role;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::VecDeque;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Input {
    text: String,
    cursor: usize,
    history: VecDeque<String>,
    history_at: Option<usize>,
    draft: String,
}

impl Input {
    pub fn text(&self) -> &str { &self.text }

    pub fn set(&mut self, text: &str) {
        self.clear();
        self.text = text.into();
        self.cursor = self.text.len();
    }

    pub fn display(&self, focused: bool) -> String {
        if focused {
            format!("{}▏{}", &self.text[..self.cursor], &self.text[self.cursor..])
        } else {
            self.text.clone()
        }
    }

    pub fn remember(&mut self) {
        if !self.text.trim().is_empty() && self.history.back() != Some(&self.text) {
            self.history.push_back(self.text.clone());
            if self.history.len() > 100 { self.history.pop_front(); }
        }
        self.clear();
    }

    fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.draft.clear();
        self.history_at = None;
    }

    pub fn complete(&mut self) -> bool {
        let Some(prefix) = self.text.get(..self.cursor).and_then(|text| text.strip_prefix('@')) else { return false };
        if !self.text[self.cursor..].is_empty() || prefix.chars().any(char::is_whitespace) { return false; }
        let role = Role::ALL.iter().map(ToString::to_string).find(|role| role.starts_with(prefix));
        let Some(role) = role else { return false };
        self.text = format!("@{role} ");
        self.cursor = self.text.len();
        true
    }

    fn insert(&mut self, text: &str) {
        let room = 16_000usize.saturating_sub(self.text.len());
        let text = &text[..text.floor_char_boundary(room.min(text.len()))];
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    pub fn key(&mut self, key: KeyEvent) {
        let previous = || self.text[..self.cursor].char_indices().next_back().map_or(0, |(index, _)| index);
        match key.code {
            KeyCode::Enter if key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) => self.insert("\n"),
            KeyCode::Char('?') if key.modifiers.contains(KeyModifiers::ALT) => self.insert("?"),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => self.clear(),
            KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Backspace => {
                let left = previous();
                self.text.replace_range(left..self.cursor, "");
                self.cursor = left;
            }
            KeyCode::Left => self.cursor = previous(),
            KeyCode::Right => self.cursor += self.text[self.cursor..].chars().next().map_or(0, char::len_utf8),
            KeyCode::Home => self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |index| index + 1),
            KeyCode::End => self.cursor = self.text[self.cursor..].find('\n').map_or(self.text.len(), |index| self.cursor + index),
            KeyCode::Up if !self.history.is_empty() => {
                if self.history_at.is_none() { self.draft.clone_from(&self.text); }
                let index = self.history_at.unwrap_or(self.history.len()).saturating_sub(1);
                self.history_at = Some(index);
                self.text.clone_from(&self.history[index]);
                self.cursor = self.text.len();
            }
            KeyCode::Down if self.history_at.is_some() => {
                self.history_at = self.history_at.map(|index| index + 1).filter(|index| *index < self.history.len());
                self.text.clone_from(self.history_at.map_or(&self.draft, |index| &self.history[index]));
                self.cursor = self.text.len();
            }
            _ => {}
        }
    }
}

/// Hard-wrap input by display cells while keeping its logical line breaks.
pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let mut row = String::new();
        let mut cells = 0;
        for grapheme in line.graphemes(true) {
            let grapheme = if grapheme.chars().any(char::is_control) { " " } else { grapheme };
            let size = grapheme.width();
            if cells > 0 && cells + size > width {
                rows.push(std::mem::take(&mut row));
                cells = 0;
            }
            row.push_str(if size > width { "…" } else { grapheme });
            cells += size.min(width);
        }
        rows.push(row);
    }
    rows
}

/// The rows to show in `height` rows: the window that holds the cursor (`▏`), else the last rows.
pub(super) fn window(rows: &[String], height: usize) -> String {
    let height = height.max(1);
    let cursor = rows.iter().position(|row| row.contains('▏')).unwrap_or(rows.len().saturating_sub(1));
    let start = (cursor + 1).saturating_sub(height);
    rows.iter().skip(start).take(height).cloned().collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_wraps_and_the_window_follows_the_cursor() {
        let rows = wrap(&format!("Message › {}▏", "word ".repeat(40)), 20);
        assert!(rows.len() > 4 && rows.iter().all(|row| row.chars().count() <= 20));
        let shown = window(&rows, 2);
        assert!(shown.contains('▏') && shown.lines().count() == 2, "{shown}");
        let mid = wrap("first line▏\nsecond\nthird\nfourth", 20);
        assert!(window(&mid, 2).starts_with("first line▏"));
    }
}
