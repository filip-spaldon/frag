use super::theme;
use crate::cli::truncate;
use crate::crew::{changes::{EndAction, Tracker}, engine::Command, model::{Changes, TaskId}};
use anyhow::{Result, ensure};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::{Constraint, Layout, Rect}, text::Line, widgets::Paragraph};
use std::path::PathBuf;

#[derive(Default)]
pub(super) struct Diff {
    rows: Vec<Change>,
    selected: usize,
    patch: String,
    offset: usize,
    confirm: Option<(ChangeAction, String)>,
}

struct Change {
    task: TaskId,
    file: Option<PathBuf>,
    label: String,
    undo: bool,
    snapshot: Option<String>,
}

enum ChangeAction {
    Undo(TaskId, Option<PathBuf>),
    Discard,
}

impl ChangeAction {
    fn token(&self) -> &'static str {
        match self { Self::Undo(..) => "undo", Self::Discard => "discard" }
    }
}

impl Diff {
    pub fn refresh(&mut self, tracker: &Tracker) -> Result<()> {
        let selection = self.rows.get(self.selected).map(|row| (row.task, row.file.clone()));
        let mut rows = Vec::new();
        for (&task, change) in &tracker.tasks {
            let committed = change.accepted && change.before != change.after;
            let stat = if change.after.is_some() || tracker.mode == Changes::Off { Some(tracker.stat(task)?) } else { None };
            let files = stat.as_ref().map_or_else(|| change.edited.iter().cloned().collect(), |stat| stat.files.clone());
            let task_undo = match tracker.mode {
                Changes::Off => false,
                Changes::Git => committed,
                Changes::Snapshots => change.after.is_some() && !files.is_empty()
                    && files.iter().all(|file| tracker.has_preimage(task, file)),
            };
            let mut label = format!("#{task} {} · {}", change.title, files_text(files.len()));
            if let Some(summary) = stat.as_ref().and_then(|stat| stat.stat.lines().last()) {
                label.push_str(&format!(" · {}", summary.trim()));
            }
            rows.push(Change { task, file: None, label, undo: task_undo, snapshot: None });
            for file in files {
                let covered = tracker.has_preimage(task, &file);
                let name = file.strip_prefix(&tracker.cwd).unwrap_or(&file);
                let label = format!("  {}{}", name.display(), if covered { "" } else { " · no undo" });
                rows.push(Change { task, file: Some(file), label,
                    undo: covered && tracker.mode == Changes::Snapshots && change.after.is_some(), snapshot: None });
            }
        }
        self.selected = selection.and_then(|selected| rows.iter().position(|row| (row.task, &row.file) == (selected.0, &selected.1))).unwrap_or(0);
        self.rows = rows;
        self.read_patch(tracker);
        Ok(())
    }

    pub fn refresh_snapshot(&mut self, tracker: &Tracker, patches: &[(TaskId, String, String)]) {
        self.rows = patches.iter().map(|(task, label, patch)| Change {
            task: *task, file: None, label: label.clone(), undo: false, snapshot: Some(patch.clone()),
        }).collect();
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
        self.read_patch(tracker);
    }

    fn read_patch(&mut self, tracker: &Tracker) {
        self.patch = self.rows.get(self.selected).map_or_else(String::new, |row| {
            if let Some(patch) = &row.snapshot { return patch.clone(); }
            let change = &tracker.tasks[&row.task];
            if change.after.is_none() && tracker.mode != Changes::Off {
                return "Patch available after capture".into();
            }
            tracker.diff(row.task, row.file.as_deref()).unwrap_or_else(|error| format!("{error:#}"))
        });
    }

    pub fn confirming(&self) -> bool { self.confirm.is_some() }

    pub fn cancel(&mut self) -> bool { self.confirm.take().is_some() }

    pub fn key(&mut self, tracker: &Tracker, key: KeyEvent, writable: bool, finish: bool) -> Result<Option<Command>> {
        if let Some((action, text)) = &mut self.confirm {
            if key.code != KeyCode::Enter {
                super::app::text_edit(text, key);
                return Ok(None);
            }
            ensure!(writable, "crew is read-only");
            ensure!(text == action.token(), "type {} to confirm", action.token());
            return Ok(self.confirm.take().map(|(action, text)| match action {
                ChangeAction::Undo(task, path) => Command::Undo(task, path, text),
                ChangeAction::Discard => Command::Finish(EndAction::Discard, Some(text)),
            }));
        }
        let previous = self.selected;
        match key.code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(self.rows.len().saturating_sub(1)),
            KeyCode::PageUp => self.offset = self.offset.saturating_sub(8),
            KeyCode::PageDown => self.offset = (self.offset + 8).min(self.patch.lines().count().saturating_sub(1)),
            KeyCode::Char('u') if writable => {
                if let Some(row) = self.rows.get(self.selected) {
                    ensure!(row.undo, "undo is unavailable for this selection");
                    self.confirm = Some((ChangeAction::Undo(row.task, row.file.clone()), String::new()));
                }
            }
            KeyCode::Char('m') if writable && finish => return Ok(Some(Command::Finish(EndAction::Merge, None))),
            KeyCode::Char('k') if writable && finish => return Ok(Some(Command::Finish(EndAction::Keep, None))),
            KeyCode::Char('d') if writable && finish => self.confirm = Some((ChangeAction::Discard, String::new())),
            _ => {}
        }
        if previous != self.selected {
            self.offset = 0;
            self.read_patch(tracker);
        }
        Ok(None)
    }

    pub fn hint(&self, writable: bool, finish: bool) -> String {
        if let Some((action, text)) = &self.confirm {
            format!("Confirm changes · type {} › {text}▏", action.token())
        } else if !writable {
            "↑↓ Select · PgUp/PgDn Patch".into()
        } else if finish {
            "↑↓ Select · PgUp/PgDn Patch · u Undo · m Merge · k Keep · d Discard".into()
        } else {
            "↑↓ Select · PgUp/PgDn Patch · u Undo".into()
        }
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        if self.rows.is_empty() {
            frame.render_widget(Paragraph::new("No changes recorded."), area);
            return;
        }
        let (list, patch) = if area.width >= 70 {
            let [list, patch] = Layout::horizontal([Constraint::Length(30), Constraint::Min(1)]).areas(area);
            (list, patch)
        } else {
            let [list, patch] = Layout::vertical([Constraint::Length((area.height / 3).clamp(1, 7)), Constraint::Min(0)]).areas(area);
            (list, patch)
        };
        let room = usize::from(list.height);
        let end = (self.selected + 1).max(room.min(self.rows.len()));
        let lines = self.rows.iter().enumerate().take(end).skip(end.saturating_sub(room)).map(|(i, row)| {
            Line::styled(truncate(&row.label, list.width.into()), if i == self.selected { theme::selected() } else { theme::plain() })
        }).collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(lines), list);
        let lines = self.patch.lines().skip(self.offset).take(patch.height.into()).map(|line| {
            let style = match line.chars().next() {
                Some('+') => theme::ok(),
                Some('-') => theme::err(),
                Some('@') => theme::accent(),
                _ => theme::plain(),
            };
            Line::styled(truncate(line, patch.width.into()), style)
        }).collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(lines), patch);
    }
}

/// "1 file", "2 files".
pub(super) fn files_text(count: usize) -> String { format!("{count} file{}", if count == 1 { "" } else { "s" }) }
