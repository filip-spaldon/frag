use crate::crew::model::Role;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::VecDeque;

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

    pub fn lines(&self) -> usize { self.text.lines().count() + usize::from(self.text.ends_with('\n')) }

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
