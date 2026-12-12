use super::theme;
use crate::cli::plain;
use crate::crew::{changes::{EndAction, TaskChanges, Tracker, clear_git_env, live_diff::{LiveFile, LiveScan}}, engine::Command, model::{Changes, TaskId}};
use anyhow::{Result, ensure};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect, style::Style, text::{Line, Span}};
use std::{cell::Cell, collections::{BTreeMap, BTreeSet}, ffi::OsStr, fs, os::unix::ffi::OsStrExt,
    path::{Path, PathBuf}, process, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}, mpsc::{self, Receiver, TryRecvError}}, time::{Duration, Instant}};
use unicode_width::UnicodeWidthStr;

/// Pause between two reads of a running task's changes.
const LIVE_PAUSE: Duration = Duration::from_secs(2);
/// Longest time one read may take.
const LIVE_LIMIT: Duration = Duration::from_secs(10);

type LiveResult = (TaskId, Option<String>, Result<Vec<LiveFile>, String>);

static LIVE_WORKER: Mutex<()> = Mutex::new(());

struct LiveJob {
    receiver: Receiver<Vec<LiveResult>>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for LiveJob {
    fn drop(&mut self) { self.cancelled.store(true, Ordering::Relaxed); }
}

/// The uncaptured changes of running tasks, read in the background.
#[derive(Default)]
struct Live {
    /// The tasks that are running now.
    tasks: BTreeSet<TaskId>,
    /// What the last read found. `note` says why there is no newer value.
    found: BTreeMap<TaskId, (Vec<LiveFile>, Option<String>)>,
    job: Option<LiveJob>,
    next: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Diff {
    /// The number of each task in its crew; a `TaskId` counts the tasks of all crews.
    pub numbers: BTreeMap<TaskId, i64>,
    rows: Vec<Change>,
    facts: Vec<String>,
    selected: usize,
    patch: Vec<Line<'static>>,
    offset: usize,
    page: Cell<usize>,
    confirm: Option<(ChangeAction, String)>,
    live: Live,
}

struct Change {
    task: TaskId,
    file: Option<PathBuf>,
    label: String,
    marker: Option<(&'static str, Style)>,
    commit: Option<String>,
    counts: Option<Counts>,
    detail: String,
    summary: String,
    undo: bool,
    hint: &'static str,
    untracked: bool,
    snapshot: Option<String>,
}

#[derive(Clone, Copy, Default)]
struct Counts {
    added: u64,
    removed: u64,
}

impl Counts {
    fn spans(self) -> Vec<Span<'static>> {
        vec![
            Span::styled(format!("+{}", self.added), theme::ok()),
            Span::raw(" "),
            Span::styled(format!("−{}", self.removed), theme::err()),
        ]
    }

    fn text(self) -> String { format!("+{} −{}", self.added, self.removed) }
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
        let selection = self.selection();
        let mut rows = Vec::new();
        // The serialized tracker is also what a reopened crew uses to locate its private store.
        let saved = (tracker.mode == Changes::Snapshots).then(|| serde_json::to_value(tracker).ok()).flatten();
        let store = saved.as_ref().and_then(|saved| saved.get("repo")?.as_str()).map(Path::new);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        for (&task, change) in &tracker.tasks {
            if self.is_live(tracker, task) {
                rows.extend(self.live_rows(tracker, task, change, home.as_deref()));
                continue;
            }
            let committed = tracker.mode == Changes::Git && change.accepted && change.before != change.after
                && change.after.is_some();
            let files = if change.after.is_some() || tracker.mode == Changes::Off {
                tracker.stat(task)?.files
            } else {
                change.edited.iter().cloned().collect()
            };
            let stats = change.before.as_deref().zip(change.after.as_deref())
                .and_then(|(before, after)| numstat(tracker, store, before, after));
            let counts = stats.as_ref().and_then(|stats| {
                stats.values().filter_map(|count| *count).reduce(|total, count| Counts {
                    added: total.added + count.added,
                    removed: total.removed + count.removed,
                })
            });
            let task_undo = match tracker.mode {
                Changes::Off => false,
                Changes::Git => committed,
                Changes::Snapshots => change.after.is_some() && !files.is_empty()
                    && files.iter().all(|file| tracker.has_preimage(task, file)),
            };
            let number = self.number(task);
            let task_detail = format!("task {number}");
            let summary = match tracker.mode {
                Changes::Snapshots if change.before.is_some() && change.after.is_some() =>
                    format!("t{number}-before → t{number}-after · private store, folder untouched"),
                Changes::Snapshots | Changes::Off => String::new(),
                Changes::Git => {
                    let mut summary = files_text(stats.as_ref().map_or_else(
                        || files.iter().filter(|file| file.starts_with(&tracker.cwd)).count(), BTreeMap::len));
                    if let Some(counts) = counts { summary.push_str(&format!(" · {}", counts.text())); }
                    if let Some(branch) = &tracker.branch { summary.push_str(&format!(" · on {branch}")); }
                    summary
                }
            };
            let marker = if change.accepted { ("✓", theme::ok()) }
                else if change.after.is_some() || !change.edited.is_empty() { ("◐", theme::accent()) }
                else { ("○", theme::dim()) };
            let commit = (tracker.mode == Changes::Git).then(|| {
                change.after.as_deref().filter(|_| committed).map_or_else(|| "no commit".to_owned(),
                    |id| id.chars().take(7).collect())
            });
            rows.push(Change {
                task, file: None, label: change.title.clone(), marker: Some(marker), commit, counts,
                detail: task_detail.clone(), summary: summary.clone(), undo: task_undo,
                hint: if !task_undo { "" } else if committed { "u revert task · type undo to confirm" }
                    else { "u undo task · type undo to confirm" },
                untracked: false, snapshot: None,
            });
            for file in files {
                let covered = tracker.has_preimage(task, &file);
                let undo = covered && tracker.mode == Changes::Snapshots && change.after.is_some();
                let outside = !file.starts_with(&tracker.cwd);
                let untracked = !covered && tracker.mode != Changes::Off;
                let label = file.strip_prefix(&tracker.cwd).map_or_else(|_| home_path(&file, home.as_deref()),
                    |relative| relative.to_string_lossy().into_owned());
                let counts = stats.as_ref().and_then(|stats| stats.get(&file).copied().flatten());
                rows.push(Change {
                    task, file: Some(file), label, marker: None, commit: None, counts,
                    detail: if outside { format!("{task_detail} · outside the repo") } else { task_detail.clone() },
                    summary: if untracked { "untracked · no undo".into() } else { summary.clone() },
                    undo, untracked, snapshot: None,
                    hint: if undo { "u undo file · type undo to confirm" }
                        else if committed && !outside { "Select task to revert with u" } else { "" },
                });
            }
        }
        self.rows = rows;
        self.select(selection);
        self.facts = facts(tracker, store, home.as_deref());
        self.read_patch(tracker);
        Ok(())
    }

    fn selection(&self) -> Option<(TaskId, Option<PathBuf>)> {
        self.rows.get(self.selected).map(|row| (row.task, row.file.clone()))
    }

    /// Selects the same change again, or its task when the file is gone.
    fn select(&mut self, selection: Option<(TaskId, Option<PathBuf>)>) {
        let at = |file: &Option<PathBuf>, task| self.rows.iter().position(|row| row.task == task && row.file == *file);
        let same = selection.as_ref().and_then(|(task, file)| at(file, *task));
        let task = selection.and_then(|(task, _)| at(&None, task));
        if same.is_none() { self.offset = 0; }
        self.selected = same.or(task).unwrap_or(0);
    }

    /// A task with a baseline and an active Executor turn, including retries.
    fn is_live(&self, tracker: &Tracker, task: TaskId) -> bool {
        tracker.mode != Changes::Off && self.live.tasks.contains(&task)
            && tracker.tasks.get(&task).is_some_and(|change| change.before.is_some() && !change.accepted)
    }

    fn live_rows(&self, tracker: &Tracker, task: TaskId, change: &TaskChanges, home: Option<&Path>) -> Vec<Change> {
        let found = self.live.found.get(&task);
        let files = found.map_or(&[][..], |(files, _)| files);
        let detail = format!("task {}", self.number(task));
        let mut summary = "running · live".to_owned();
        if let Some(note) = found.and_then(|(_, note)| note.as_ref()) { summary.push_str(&format!(" · not updated: {note}")); }
        let row = |file: Option<PathBuf>, label, counts| Change {
            task, file, label, marker: None, commit: None, counts, detail: detail.clone(), summary: summary.clone(),
            undo: false, hint: "", untracked: false, snapshot: None,
        };
        let mut rows = vec![Change {
            marker: Some(("◐", theme::accent())), commit: (tracker.mode == Changes::Git).then(|| "no commit".to_owned()),
            ..row(None, change.title.clone(), self.live_counts(task))
        }];
        rows.extend(files.iter().map(|file| {
            let label = file.path.strip_prefix(&tracker.cwd).map_or_else(|_| home_path(&file.path, home),
                |relative| relative.to_string_lossy().into_owned());
            let mut row = row(Some(file.path.clone()), label, file.counts.map(|(added, removed)| Counts { added, removed }));
            row.untracked = !tracker.has_preimage(task, &file.path);
            if !file.path.starts_with(&tracker.cwd) { row.detail.push_str(" · outside the repo"); }
            row
        }));
        rows
    }

    fn live_counts(&self, task: TaskId) -> Option<Counts> {
        self.live.found.get(&task)?.0.iter().filter_map(|file| file.counts).map(|(added, removed)| Counts { added, removed })
            .reduce(|total, count| Counts { added: total.added + count.added, removed: total.removed + count.removed })
    }

    /// The lines a running task added and removed so far, for the Tasks pane.
    pub fn live_stat(&self, task: TaskId) -> Option<(u64, u64)> {
        self.live.tasks.contains(&task).then(|| self.live_counts(task)).flatten().map(|counts| (counts.added, counts.removed))
    }

    /// Which tasks run now. Reads them at the next `poll` when the tab just opened.
    /// Says whether the set changed: the rows of a task that stopped need a `refresh`.
    pub fn set_running(&mut self, tasks: BTreeSet<TaskId>, opened: bool) -> bool {
        let changed = self.live.tasks != tasks;
        if changed || opened {
            self.live.job = None;
            self.live.next = None;
            self.live.found.clear();
        }
        self.live.tasks = tasks;
        changed
    }

    pub fn close_live(&mut self) {
        self.live = Live::default();
    }

    /// Takes in a finished read and starts the next one when it is due. Never waits.
    pub fn poll(&mut self, tracker: &Tracker, now: Instant) {
        if let Some(job) = &self.live.job {
            let results = match job.receiver.try_recv() {
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => { self.live.job = None; return; }
                Ok(results) => results,
            };
            self.live.job = None;
            self.live.next = Some(now + LIVE_PAUSE);
            for (task, before, result) in results {
                if !self.is_live(tracker, task) || tracker.tasks[&task].before != before { continue; }
                match result {
                    Ok(files) => { self.live.found.insert(task, (files, None)); }
                    Err(note) => self.live.found.entry(task).or_default().1 = Some(note),
                }
            }
            self.show_live(tracker);
            return;
        }
        let tasks: Vec<TaskId> = self.live.tasks.iter().copied().filter(|task| self.is_live(tracker, *task)).collect();
        if tasks.is_empty() || self.live.next.is_some_and(|next| now < next) { return; }
        let (tx, receiver) = mpsc::channel();
        let tracker = tracker.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        self.live.job = Some(LiveJob { receiver, cancelled });
        std::thread::spawn(move || {
            // A closed console may still be unwinding its cancelled read.
            let Ok(worker) = LIVE_WORKER.lock() else { return };
            let deadline = Instant::now() + LIVE_LIMIT;
            let results = tasks.into_iter().map(|task| {
                let result = LiveScan::new(&tracker, &worker_cancelled).and_then(|scan| scan.run(&tracker, task, deadline))
                    .map_err(|error| format!("{error:#}"));
                (task, tracker.tasks[&task].before.clone(), result)
            }).collect();
            drop(worker);
            let _ = tx.send(results);
        });
    }

    /// Replaces the rows of the running tasks only: the others need no Git.
    fn show_live(&mut self, tracker: &Tracker) {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let selection = self.selection();
        for (&task, change) in &tracker.tasks {
            if !self.is_live(tracker, task) { continue; }
            let Some(start) = self.rows.iter().position(|row| row.task == task) else { continue };
            let end = start + self.rows[start..].iter().take_while(|row| row.task == task).count();
            let rows = self.live_rows(tracker, task, change, home.as_deref());
            self.rows.splice(start..end, rows);
        }
        let live = selection.as_ref().is_some_and(|(task, _)| self.is_live(tracker, *task));
        self.select(selection);
        if live { self.read_patch(tracker); }
    }

    pub fn refresh_snapshot(&mut self, tracker: &Tracker, patches: &[(TaskId, String, String)]) {
        self.rows = patches.iter().map(|(task, label, patch)| Change {
            task: *task, file: None, label: label.clone(), marker: None, commit: None, counts: None,
            detail: String::new(), summary: String::new(), undo: false, hint: "", untracked: false,
            snapshot: Some(patch.clone()),
        }).collect();
        self.facts.clear();
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
        self.read_patch(tracker);
    }

    fn read_patch(&mut self, tracker: &Tracker) {
        self.patch.clear();
        let Some(row) = self.rows.get(self.selected) else { return };
        let raw = if let Some(patch) = &row.snapshot {
            std::borrow::Cow::Borrowed(patch.as_str())
        } else {
            let result = match tracker.tasks.get(&row.task) {
                _ if self.is_live(tracker, row.task) => Ok(match self.live.found.get(&row.task) {
                    None => "Reading the changes…".into(),
                    Some((files, _)) if files.is_empty() => "No changes yet.".into(),
                    Some((files, _)) => files.iter().filter(|file| row.file.as_ref().is_none_or(|path| *path == file.path))
                        .map(|file| file.patch.as_str()).collect(),
                }),
                Some(change) if change.after.is_some() || tracker.mode == Changes::Off =>
                    tracker.diff(row.task, row.file.as_deref()),
                _ => Ok("Patch available after capture".into()),
            };
            std::borrow::Cow::Owned(result.unwrap_or_else(|error| format!("{error:#}")))
        };
        let preview = crate::crew::snapshot::clip_diff(&raw, crate::crew::snapshot::DIFF_LIMIT);
        let multiple = row.file.is_none() && preview.lines().filter(|line| line.starts_with("diff --git ")).take(2).count() > 1;
        self.patch = patch_lines(preview, multiple);
        if preview.len() < raw.len() { self.patch.push(Line::styled("Patch truncated.", theme::dim())); }
        if self.patch.is_empty() { self.patch.push(Line::styled("No patch recorded.", theme::dim())); }
        if !row.hint.is_empty() {
            self.patch.push(Line::default());
            self.patch.push(Line::styled(row.hint, theme::dim()));
        }
        self.offset = self.offset.min(self.patch.len().saturating_sub(1));
    }

    fn last_offset(&self) -> usize { self.patch.len().saturating_sub(self.page.get().max(1)) }

    fn number(&self, task: TaskId) -> i64 { self.numbers.get(&task).copied().unwrap_or(task) }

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
            KeyCode::PageUp => self.offset = self.offset.min(self.last_offset()).saturating_sub(self.page.get().clamp(1, 8)),
            KeyCode::PageDown => self.offset = (self.offset + self.page.get().clamp(1, 8)).min(self.last_offset()),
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
        if area.is_empty() { return; }
        if self.rows.is_empty() {
            frame.buffer_mut().set_stringn(area.x, area.y, "No changes recorded.", area.width.into(), theme::dim());
            return;
        }

        if area.width >= 80 {
            let list_width = (u32::from(area.width) * 43 / 100).min(46) as u16;
            let list = Rect::new(area.x, area.y, list_width, area.height);
            let patch = Rect::new(list.right() + 3, area.y, area.width - list.width - 3, area.height);
            let height = self.draw_list(frame, list, true).max(self.draw_patch(frame, patch));
            for y in area.y..area.y + height {
                frame.buffer_mut().set_string(list.right() + 1, y, "│", theme::line());
            }
        } else {
            let full_list = self.rows.len() + self.facts.len() + 3;
            let list_height = full_list.min(usize::from((area.height / 2).max(1))) as u16;
            let list = Rect::new(area.x, area.y, area.width, list_height);
            let patch = Rect::new(area.x, list.bottom(), area.width, area.height - list.height);
            self.draw_list(frame, list, false);
            self.draw_patch(frame, patch);
        }
    }

    fn draw_list(&self, frame: &mut Frame, area: Rect, wide: bool) -> u16 {
        let buf = frame.buffer_mut();
        let mut y = area.y;
        let width = usize::from(area.width);
        if area.height >= 2 {
            let header = "Task / file";
            buf.set_stringn(area.x, y, header, width, theme::bold());
            if width >= header.len() + " Changes".len() {
                buf.set_string(area.right() - 7, y, "Changes", theme::bold());
            }
            y += 1;
        }
        if area.height >= 3 {
            buf.set_string(area.x, y, "─".repeat(width), theme::line());
            y += 1;
        }

        let room = usize::from(area.bottom() - y);
        let facts_height = if self.facts.is_empty() { 0 } else { self.facts.len() + 1 };
        let show_facts = facts_height < room && (wide || self.selected + 1 >= self.rows.len()
            || self.rows.len() + facts_height <= room);
        let room = if show_facts { room - facts_height } else { room };
        let start = (self.selected + 1).saturating_sub(room);
        for (index, row) in self.rows.iter().enumerate().skip(start).take(room) {
            let selected = index == self.selected;
            if selected { buf.set_style(Rect::new(area.x, y, area.width, 1), theme::selected()); }
            let mut label = vec![Span::styled(if selected { "▌" } else { " " }, theme::accent())];
            if let Some((marker, style)) = row.marker {
                label.push(Span::styled(marker, style));
                label.push(Span::raw(format!(" {}  ", self.number(row.task))));
            } else if row.file.is_some() {
                label.push(Span::raw("    "));
            }
            if let Some(commit) = &row.commit {
                label.push(Span::styled(format!("{commit}  "), theme::dim()));
            }
            label.push(Span::raw(row.label.as_str()));

            let changes = Line::from(if row.untracked { vec![Span::styled("untracked", theme::dim())] }
                else { row.counts.map_or_else(Vec::new, Counts::spans) });
            let right_width = changes.width();
            if right_width > 0 && right_width + 7 <= width {
                let x = area.right() - right_width as u16;
                buf.set_line(area.x, y, &Line::from(label), x - area.x - 1);
                buf.set_line(x, y, &changes, right_width as u16);
            } else {
                buf.set_line(area.x, y, &Line::from(label), area.width);
            }
            y += 1;
        }
        if show_facts && facts_height > 0 {
            y += 1;
            for fact in &self.facts {
                buf.set_stringn(area.x, y, fact, width, theme::dim());
                y += 1;
            }
        }
        y - area.y
    }

    fn draw_patch(&self, frame: &mut Frame, area: Rect) -> u16 {
        if area.is_empty() { return 0; }
        let row = &self.rows[self.selected];
        let buf = frame.buffer_mut();
        let mut y = area.y;
        let width = usize::from(area.width);
        if area.height >= 3 {
            let commit = row.commit.as_deref().filter(|commit| *commit != "no commit");
            let detail = commit.map_or_else(|| std::borrow::Cow::Borrowed(row.detail.as_str()),
                |_| std::borrow::Cow::Owned(format!("{} · {}", row.label, row.detail)));
            let label = commit.unwrap_or(&row.label);
            let detail_below = row.file.is_some() && area.height >= 6 && label.width() + 2 + detail.width() > width;
            let (label, label_width) = if row.file.is_some() {
                let room = if detail_below { width } else { width.saturating_sub(detail.width() + 2).max(width / 3).max(1) };
                (std::borrow::Cow::Owned(super::ui::tail_fit(label, room)), room)
            } else {
                (std::borrow::Cow::Borrowed(label), width)
            };
            let (x, _) = buf.set_stringn(area.x, y, label, label_width, theme::bold());
            y += 1;
            if detail_below {
                buf.set_stringn(area.x, y, detail, width, theme::dim());
                y += 1;
            } else if x + 2 < area.right() {
                buf.set_stringn(x + 2, y - 1, detail, usize::from(area.right() - x - 2), theme::dim());
            }
        }
        if area.height >= 4 && !row.summary.is_empty() {
            buf.set_stringn(area.x, y, &row.summary, width, theme::dim());
            y += 1;
        }
        if area.height >= 5 { y += 1; }

        let room = usize::from(area.bottom() - y);
        self.page.set(room);
        for line in self.patch.iter().skip(self.offset.min(self.last_offset())).take(room) {
            buf.set_line(area.x, y, line, area.width);
            y += 1;
        }
        y - area.y
    }
}

fn patch_lines(raw: &str, multiple: bool) -> Vec<Line<'static>> {
    let mut in_file = false;
    let mut in_hunk = false;
    let mut deleted_path = None;
    let mut file_mode = None;
    let mut lines = Vec::new();
    for line in raw.lines() {
        if line.starts_with("diff --git ") {
            lines.extend(file_mode.take());
            in_file = true;
            in_hunk = false;
            deleted_path = None;
            continue;
        }
        if line.starts_with("@@") {
            in_hunk = true;
            file_mode = None;
        }
        if in_file && !in_hunk {
            if line.starts_with("index ") { continue; }
            if line.starts_with("new file mode ") || line.starts_with("deleted file mode ") {
                file_mode = Some(Line::styled(line.to_owned(), theme::dim()));
                continue;
            }
            if let Some(path) = line.strip_prefix("--- ") {
                deleted_path = Some(path);
                continue;
            }
            if let Some(path) = line.strip_prefix("+++ ") {
                if multiple {
                    let path = if path == "/dev/null" { deleted_path.unwrap_or(path) } else { path };
                    let path = path.strip_prefix("a/").or_else(|| path.strip_prefix("b/")).unwrap_or(path).trim_end();
                    lines.push(Line::styled(plain(path).into_owned(), theme::bold()));
                }
                continue;
            }
        }
        let style = match line.as_bytes().first() {
            Some(b'+') => theme::ok(),
            Some(b'-') => theme::err(),
            Some(b'@') => theme::accent(),
            _ if !in_hunk || line.starts_with('\\') => theme::dim(),
            _ => theme::plain(),
        };
        lines.push(Line::styled(plain(line).replace('\t', "    "), style));
    }
    lines.extend(file_mode);
    lines
}

fn home_path(path: &Path, home: Option<&Path>) -> String {
    let shown = home.and_then(|home| path.strip_prefix(home).ok())
        .map_or_else(|| path.to_string_lossy().into_owned(), |path| Path::new("~").join(path).to_string_lossy().into_owned());
    plain(&shown).replace(['\n', '\t'], " ")
}

fn read_git(tracker: &Tracker, store: Option<&Path>, args: &[&str]) -> Option<Vec<u8>> {
    let mut git = process::Command::new("git");
    clear_git_env(&mut git);
    git.env("GIT_OPTIONAL_LOCKS", "0").env("GIT_NO_LAZY_FETCH", "1")
        .args(["-c", "core.fsmonitor=false"]).current_dir(&tracker.cwd);
    if let Some(store) = store {
        git.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1").arg("--git-dir").arg(store).arg("--work-tree=/").current_dir("/");
    }
    let output = git.args(args).output().ok()?;
    output.status.success().then_some(output.stdout)
}

fn numstat(tracker: &Tracker, store: Option<&Path>, before: &str, after: &str)
    -> Option<BTreeMap<PathBuf, Option<Counts>>>
{
    if tracker.mode == Changes::Snapshots && store.is_none() { return None; }
    if ![before, after].iter().all(|id| matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit())) {
        return None;
    }
    let output = read_git(tracker, store, &["diff", "--numstat", "-z", "--no-ext-diff",
        "--no-textconv", "--no-renames", before, after, "--"])?;
    let root = if store.is_some() { Path::new("/") } else { &tracker.cwd };
    Some(output.split(|byte| *byte == 0).filter(|record| !record.is_empty()).filter_map(|record| {
        let mut fields = record.splitn(3, |byte| *byte == b'\t');
        let added = fields.next()?;
        let removed = fields.next()?;
        let path = root.join(OsStr::from_bytes(fields.next()?));
        let number = |bytes| std::str::from_utf8(bytes).ok()?.parse().ok();
        let counts = number(added).zip(number(removed)).map(|(added, removed)| Counts { added, removed });
        Some((path, counts))
    }).collect())
}

fn store_bytes(path: &Path) -> std::io::Result<u64> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() { return Ok(metadata.len()); }
    fs::read_dir(path)?.try_fold(0, |total, entry| Ok(total + store_bytes(&entry?.path())?))
}

fn facts(tracker: &Tracker, store: Option<&Path>, home: Option<&Path>) -> Vec<String> {
    match tracker.mode {
        Changes::Snapshots => {
            let captures: usize = tracker.tasks.values()
                .map(|task| usize::from(task.before.is_some()) + usize::from(task.after.is_some())).sum();
            let mut summary = format!("{captures} snapshot{}", if captures == 1 { "" } else { "s" });
            if let Some(bytes) = store.and_then(|path| store_bytes(path).ok()) {
                summary.push_str(&format!(" · store {:.1} MB", bytes as f64 / 1_000_000.0));
            }
            let mut facts = vec![summary];
            if let Some(path) = store { facts.push(home_path(path, home)); }
            facts
        }
        Changes::Git => {
            let Some(branch) = &tracker.branch else { return Vec::new() };
            let mut summary = format!("branch {branch}");
            let mut branch_found = false;
            if let Some(base) = &tracker.base {
                let range = format!("refs/heads/{base}..refs/heads/{branch}");
                if let Some(count) = read_git(tracker, None, &["rev-list", "--count", &range])
                    .and_then(|bytes| std::str::from_utf8(&bytes).ok()?.trim().parse::<usize>().ok())
                {
                    branch_found = true;
                    summary.push_str(&format!(" · {count} commit{} on {base}", if count == 1 { "" } else { "s" }));
                }
            }
            let mut facts = vec![summary];
            if branch_found && read_git(tracker, None, &["remote"]).is_some_and(|out| out.is_empty()) {
                facts.push("nothing is pushed".into());
            }
            facts
        }
        Changes::Off => Vec::new(),
    }
}

/// "1 file", "2 files".
pub(super) fn files_text(count: usize) -> String { format!("{count} file{}", if count == 1 { "" } else { "s" }) }

#[cfg(test)]
#[path = "crew_diff_tests.rs"]
mod tests;
