//! `tab` in the Folder field of a new session: the folders that go on as the text does.

use super::theme::{dim, selected};
use crate::crew::mentions::{self, Kind};
use ratatui::text::{Line, Span};
use std::path::Path;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Debug, Default)]
pub struct FolderNames {
    /// The text these are for.
    typed: String,
    /// Each as the whole text would be, with a `/` at its end.
    names: Vec<String>,
    /// The one `tab` has put in the field; the next `tab` takes the one after it.
    at: Option<usize>,
}

impl FolderNames {
    /// Reads the folder that `typed` is in. Names that begin as typed come alone, else those that contain it.
    pub fn read(typed: &str, home: &Path) -> Self {
        let listing = mentions::list(mentions::folder_of(typed), Path::new("."), home);
        let mut names: Vec<String> = mentions::entries(typed, &[], Some(&listing)).into_iter()
            .filter(|entry| entry.kind == Kind::Folder).map(|entry| entry.name).collect();
        if names.iter().any(|name| goes_on(name, typed)) { names.retain(|name| goes_on(name, typed)); }
        Self { typed: typed.into(), names, at: None }
    }

    /// Whether these belong to the text as it stands in the field.
    pub fn is_for(&self, text: &str) -> bool { self.at.and_then(|at| self.names.get(at)).unwrap_or(&self.typed) == text }

    /// What `tab` makes of the text: as much as all names share, else one after the other.
    pub fn next(&mut self, back: bool) -> Option<String> {
        let last = self.names.len().checked_sub(1)?;
        if self.at.is_none() {
            let shared = shared(&self.names);
            if last > 0 && shared.chars().count() > self.typed.chars().count() && goes_on(&shared, &self.typed) { return Some(shared); }
        }
        let at = match (self.at, back) {
            (None, false) => 0,
            (None, true) => last,
            (Some(at), false) => if at == last { 0 } else { at + 1 },
            (Some(at), true) => at.checked_sub(1).unwrap_or(last),
        };
        // With one name there is nothing to go through: the next `tab` goes on inside it.
        if last > 0 { self.at = Some(at); }
        Some(self.names[at].clone())
    }

    /// The names in one row, from the chosen one on when it would not fit. None when there is nothing to choose.
    pub fn line(&self, width: usize) -> Option<Line<'static>> {
        if self.names.is_empty() || self.names.len() == 1 && self.names[0].trim_end_matches('/') == self.typed.trim_end_matches('/') { return None; }
        let folder = mentions::folder_of(&self.typed).len();
        let own: Vec<&str> = self.names.iter().map(|name| name.get(folder..).unwrap_or(name)).collect();
        let at = self.at.unwrap_or(0);
        // Room for `… 9999 more`.
        let room = width.saturating_sub(2 + 12);
        let fits = |from: usize| {
            let mut used = 0;
            own[from..].iter().take_while(|name| { used += name.width() + 2; used <= room + 2 }).count().max(1)
        };
        let from = if at < fits(0) { 0 } else { at };
        let shown = fits(from);
        let mut spans = vec![Span::raw("  ")];
        for (i, name) in own.iter().enumerate().skip(from).take(shown) {
            if i > from { spans.push(Span::raw("  ")); }
            spans.push(Span::styled(super::ui::head_fit(name, room.max(1)), if self.at == Some(i) { selected() } else { dim() }));
        }
        if own.len() > shown { spans.push(Span::styled(format!("  … {} more", own.len() - shown), dim())); }
        Some(Line::from(spans))
    }
}

fn goes_on(name: &str, typed: &str) -> bool { name.to_lowercase().starts_with(&typed.to_lowercase()) }

fn shared(names: &[String]) -> String {
    let Some(first) = names.first() else { return String::new() };
    let same = |name: &String| first.chars().zip(name.chars()).take_while(|(a, b)| a == b).count();
    first.chars().take(names.iter().map(same).min().unwrap_or(0)).collect()
}
