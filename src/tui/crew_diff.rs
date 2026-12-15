use super::{console::{Pane, Pointer}, mouse::{self, Target}, crew_input::{Cursor, Input}, theme};
use crate::cli::plain;
use crate::crew::{changes::{EndAction, TaskChanges, Tracker, DIFF_TIMEOUT, live_diff::{LiveFile, LiveScan}}, engine::Command, model::{Changes, TaskId}};
use anyhow::{Result, ensure};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect, style::Style, text::{Line, Span}};
use std::{cell::Cell, collections::{BTreeMap, BTreeSet}, ffi::OsStr, fs, os::unix::ffi::OsStrExt,
    path::{Path, PathBuf}, sync::{Arc, LazyLock, Mutex, atomic::{AtomicBool, Ordering}, mpsc::{self, Receiver, TryRecvError}}, time::{Duration, Instant}};
use unicode_width::UnicodeWidthStr;

/// Pause between two reads of a running task's changes.
const LIVE_PAUSE: Duration = Duration::from_secs(2);
type LiveResult = (TaskId, Option<String>, Result<Vec<LiveFile>, String>);
type CapturedRows = (Vec<Change>, Vec<String>);

type ReadWork = Box<dyn FnOnce() + Send>;

static READ_WORKERS: LazyLock<mpsc::SyncSender<ReadWork>> = LazyLock::new(|| {
    let (send, receive) = mpsc::sync_channel::<ReadWork>(32);
    let receive = Arc::new(Mutex::new(receive));
    for _ in 0..2 {
        let receive = receive.clone();
        std::thread::spawn(move || loop {
            let job = receive.lock().unwrap().recv();
            let Ok(job) = job else { break };
            job();
        });
    }
    send
});

struct ReadJob<T> {
    receiver: Receiver<T>,
    cancelled: Arc<AtomicBool>,
}

impl<T> Drop for ReadJob<T> {
    fn drop(&mut self) { self.cancelled.store(true, Ordering::Relaxed); }
}

// Dropping a job cancels in-flight Git and skips queued work.
fn read_in_background<T: Send + 'static>(read: impl FnOnce(&AtomicBool) -> T + Send + 'static) -> Option<ReadJob<T>> {
    let (tx, receiver) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = cancelled.clone();
    READ_WORKERS.try_send(Box::new(move || {
        if !worker_cancelled.load(Ordering::Relaxed) {
            let _ = tx.send(read(&worker_cancelled));
        }
    })).ok()?;
    Some(ReadJob { receiver, cancelled })
}

fn completed<T>(job: &mut Option<ReadJob<T>>) -> Option<T> {
    match job.as_ref()?.receiver.try_recv() {
        Err(TryRecvError::Empty) => None,
        result => { *job = None; result.ok() }
    }
}

/// The uncaptured changes of running tasks, read in the background.
#[derive(Default)]
struct Live {
    /// The tasks that are running now.
    tasks: BTreeSet<TaskId>,
    /// What the last read found. `note` says why there is no newer value.
    found: BTreeMap<TaskId, (Vec<LiveFile>, Option<String>)>,
    job: Option<ReadJob<Vec<LiveResult>>>,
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
    horizontal: usize,
    pub branch_scroll: usize,
    max_horizontal: Cell<usize>,
    rows_job: Option<ReadJob<Result<CapturedRows>>>,
    patch_job: Option<ReadJob<Vec<Line<'static>>>>,
    read_error: Option<String>,
    source: Option<(String, PathBuf)>,
    confirm: Option<(ChangeAction, Input)>,
    live: Live,
}

#[derive(Clone)]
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
    notices: Vec<String>,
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
    pub fn refresh(&mut self, sid: &str, tracker: &Tracker) {
        let source = (sid.to_owned(), tracker.cwd.clone());
        if self.source.as_ref() != Some(&source) {
            self.live.found.clear();
            self.live.next = None;
            self.rows.clear();
            self.facts.clear();
            self.selected = 0;
            self.offset = 0;
            self.horizontal = 0;
            self.branch_scroll = 0;
            self.source = Some(source);
        }
        self.confirm = None;
        self.patch_job = None;
        self.live.job = None;
        self.read_error = None;
        let tracker = tracker.clone();
        let view = Self { numbers: self.numbers.clone(), live: Live { tasks: self.live.tasks.clone(), ..Live::default() }, ..Self::default() };
        self.rows_job = read_in_background(move |cancelled| view.read_rows(&tracker, cancelled));
        if self.rows_job.is_none() {
            self.rows.clear();
            self.read_error = Some("Diff unavailable: background reads are busy".into());
        }
    }

    fn read_rows(&self, tracker: &Tracker, cancelled: &AtomicBool) -> Result<CapturedRows> {
        let mut rows = Vec::new();
        let deadline = Instant::now() + DIFF_TIMEOUT;
        // The serialized tracker is also what a reopened crew uses to locate its private store.
        let saved = (tracker.mode == Changes::Snapshots).then(|| serde_json::to_value(tracker).ok()).flatten();
        let store = saved.as_ref().and_then(|saved| saved.get("repo")?.as_str()).map(Path::new);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let mut tasks = tracker.modes().flat_map(|mode| mode.tasks.iter().map(move |(&id, change)| (id, change, mode)))
            .collect::<Vec<_>>();
        tasks.sort_unstable_by_key(|(id, ..)| *id);
        for (task, change, tracker) in tasks {
            ensure!(!cancelled.load(Ordering::Relaxed), "Diff read cancelled");
            ensure!(Instant::now() < deadline, "Diff read timed out");
            if self.is_live(tracker, task) {
                rows.extend(self.live_rows(tracker, task, change, home.as_deref()));
                continue;
            }
            let committed = tracker.mode == Changes::Git && change.accepted && change.before != change.after
                && change.after.is_some();
            let files = if change.after.is_some() || tracker.mode == Changes::Off {
                tracker.stat_until(task, deadline, Some(cancelled))?.files
            } else {
                change.edited.iter().cloned().collect()
            };
            let stats = change.before.as_deref().zip(change.after.as_deref())
                .and_then(|(before, after)| numstat(tracker, before, after, deadline, cancelled));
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
                untracked: false, notices: change.protected.iter().map(|path| protected_notice(path)).collect(),
                snapshot: None,
            });
            for file in files {
                let covered = tracker.has_preimage(task, &file);
                let undo = covered && tracker.mode == Changes::Snapshots && change.after.is_some();
                let outside = !file.starts_with(&tracker.cwd);
                let untracked = !covered && tracker.mode != Changes::Off;
                let label = file.strip_prefix(&tracker.cwd).map_or_else(|_| home_path(&file, home.as_deref()),
                    |relative| relative.to_string_lossy().into_owned());
                let counts = stats.as_ref().and_then(|stats| stats.get(&file).copied().flatten());
                let notices = if untracked {
                    untracked_notices(outside)
                } else { Vec::new() };
                rows.push(Change {
                    task, file: Some(file), label, marker: None, commit: None, counts,
                    detail: if outside { format!("{task_detail} · outside the repo") } else { task_detail.clone() },
                    summary: if untracked { "untracked · no undo".into() } else { summary.clone() },
                    undo, untracked, notices, snapshot: None,
                    hint: if undo { "u undo file · type undo to confirm" }
                        else if committed && !outside { "Select task to revert with u" } else { "" },
                });
            }
        }
        let mut summaries = facts(tracker, store, home.as_deref(), deadline, cancelled);
        if tracker.mode != Changes::Git && let Some(git) = tracker.git_tracker() {
            summaries.extend(facts(git, None, home.as_deref(), deadline, cancelled));
        }
        Ok((rows, summaries))
    }

    pub(super) fn identity(&self) -> String {
        format!("{:?} {} {:?}", self.selection(), self.confirming(), self.branch_summary())
    }

    pub(super) fn input_mut(&mut self) -> Option<&mut Input> {
        self.confirm.as_mut().map(|(_, input)| input)
    }

    pub(super) fn input_controls(&self, area: Rect, column: usize) {
        if let Some((_, input)) = &self.confirm { input.mouse_line(area, column); }
    }

    pub(super) fn choose_row(&mut self, index: usize, tracker: &Tracker) {
        if index < self.rows.len() && index != self.selected {
            self.selected = index;
            self.offset = 0;
            self.horizontal = 0;
            self.request_patch(tracker);
        }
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
            undo: false, hint: "", untracked: false, notices: Vec::new(), snapshot: None,
        };
        let mut rows = vec![Change {
            marker: Some(("◐", theme::accent())), commit: (tracker.mode == Changes::Git).then(|| "no commit".to_owned()),
            ..row(None, change.title.clone(), self.live_counts(task))
        }];
        rows.extend(files.iter().map(|file| {
            let label = file.path.strip_prefix(&tracker.cwd).map_or_else(|_| home_path(&file.path, home),
                |relative| relative.to_string_lossy().into_owned());
            let mut row = row(Some(file.path.clone()), label, file.counts.map(|(added, removed)| Counts { added, removed }));
            let outside = !file.path.starts_with(&tracker.cwd);
            row.untracked = !tracker.has_preimage(task, &file.path);
            if outside { row.detail.push_str(" · outside the repo"); }
            if row.untracked {
                row.summary = "untracked · no undo".into();
                row.notices = untracked_notices(outside);
            }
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
        self.rows_job = None;
        self.patch_job = None;
        self.confirm = None;
    }

    fn poll_captured(&mut self, tracker: &Tracker) {
        if let Some(result) = completed(&mut self.rows_job) {
            match result {
                Ok((rows, facts)) => {
                    let selection = self.selection();
                    self.rows = rows;
                    self.facts = facts;
                    self.select(selection);
                    if !self.show_live(tracker) { self.request_patch(tracker); }
                }
                Err(error) => {
                    self.rows.clear();
                    self.read_error = Some(format!("Diff unavailable: {error:#}"));
                }
            }
        }
        if let Some(patch) = completed(&mut self.patch_job) {
            self.patch = patch;
            self.offset = self.offset.min(self.last_offset());
        }
    }

    /// Takes in finished reads and starts the next live read when due.
    pub fn poll(&mut self, tracker: &Tracker, data: &Path, now: Instant) {
        self.poll_captured(tracker);
        if self.rows_job.is_some() { return; }
        if let Some(results) = completed(&mut self.live.job) {
            self.live.next = Some(now + LIVE_PAUSE);
            for (task, before, result) in results {
                if !self.is_live(tracker, task) || tracker.tasks[&task].before != before { continue; }
                match result {
                    Ok(files) => { self.live.found.insert(task, (files, None)); }
                    Err(note) => self.live.found.entry(task).or_default().1 = Some(note),
                }
            }
            self.show_live(tracker);
        }
        if self.live.job.is_some() || self.live.next.is_some_and(|next| now < next) { return; }
        let tasks: Vec<TaskId> = self.live.tasks.iter().copied().filter(|task| self.is_live(tracker, *task)).collect();
        if tasks.is_empty() { return; }
        let tracker = tracker.clone();
        let data = data.to_path_buf();
        self.live.job = read_in_background(move |cancelled| {
            let deadline = Instant::now() + DIFF_TIMEOUT;
            tasks.into_iter().map(|task| {
                let result = LiveScan::new(&tracker, &data, cancelled, deadline).and_then(|scan| scan.run(&tracker, task, deadline))
                    .map_err(|error| format!("{error:#}"));
                (task, tracker.tasks[&task].before.clone(), result)
            }).collect()
        });
        if self.live.job.is_none() { self.live.next = Some(now + LIVE_PAUSE); }
    }

    /// Replaces the rows of the running tasks only: the others need no Git.
    fn show_live(&mut self, tracker: &Tracker) -> bool {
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
        if live { self.request_patch(tracker); }
        live
    }

    pub fn refresh_snapshot(&mut self, tracker: &Tracker, patches: &[(TaskId, String, String)]) {
        self.rows = patches.iter().map(|(task, label, patch)| Change {
            task: *task, file: None, label: label.clone(), marker: None, commit: None, counts: None,
            detail: String::new(), summary: String::new(), undo: false, hint: "", untracked: false, notices: Vec::new(),
            snapshot: Some(patch.clone()),
        }).collect();
        self.facts.clear();
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
        self.request_patch(tracker);
    }

    fn request_patch(&mut self, tracker: &Tracker) {
        self.patch_job = None;
        self.patch.clear();
        let Some(row) = self.rows.get(self.selected) else { return };
        if self.rows_job.is_some() { return; }
        let tracker = tracker.task_tracker(row.task);
        if let Some(patch) = &row.snapshot {
            self.patch = render_patch(row, patch);
        } else if self.is_live(tracker, row.task) {
            let raw: String = match self.live.found.get(&row.task) {
                None => "Reading the changes…".into(),
                Some((files, _)) if files.is_empty() => "No changes yet.".into(),
                Some((files, _)) => files.iter().filter(|file| row.file.as_ref().is_none_or(|path| *path == file.path))
                    .map(|file| file.patch.as_str()).collect(),
            };
            self.patch = render_patch(row, &raw);
        } else if tracker.tasks.get(&row.task).is_some_and(|change| change.after.is_some() || tracker.mode == Changes::Off) {
            let row = row.clone();
            let tracker = tracker.clone();
            self.patch_job = read_in_background(move |cancelled| {
                let raw = tracker.diff_until(row.task, row.file.as_deref(), Instant::now() + DIFF_TIMEOUT, Some(cancelled))
                    .unwrap_or_else(|error| format!("Patch unavailable: {error:#}"));
                render_patch(&row, &raw)
            });
            if self.patch_job.is_none() { self.patch = render_patch(&self.rows[self.selected], "Patch unavailable: background reads are busy"); }
        } else {
            self.patch = render_patch(row, "Patch available after capture");
        }
    }

    pub(super) fn reading(&self) -> bool { self.rows_job.is_some() || self.patch_job.is_some() }

    pub(super) fn scroll_line(&mut self, up: bool) {
        self.offset = if up { self.offset.saturating_sub(1) } else { (self.offset + 1).min(self.last_offset()) };
    }

    fn last_offset(&self) -> usize { self.patch.len().saturating_sub(self.page.get().max(1)) }

    fn number(&self, task: TaskId) -> i64 { self.numbers.get(&task).copied().unwrap_or(task) }

    pub fn confirming(&self) -> bool { self.confirm.is_some() }

    pub fn cancel(&mut self) -> bool { self.confirm.take().is_some() }

    pub fn key(&mut self, tracker: &Tracker, key: KeyEvent, writable: bool, finish: bool) -> Result<Option<Command>> {
        if let Some((action, text)) = &mut self.confirm {
            if key.code != KeyCode::Enter {
                text.key_line(key);
                return Ok(None);
            }
            ensure!(writable, "crew is read-only");
            ensure!(text.text() == action.token(), "type {} to confirm", action.token());
            return Ok(self.confirm.take().map(|(action, text)| match action {
                ChangeAction::Undo(task, path) => Command::Undo(task, path, text.into_text()),
                ChangeAction::Discard => Command::Finish(EndAction::Discard, Some(text.into_text())),
            }));
        }
        match key.code {
            KeyCode::Up => self.choose_row(self.selected.saturating_sub(1), tracker),
            KeyCode::Down => self.choose_row(self.selected + 1, tracker),
            KeyCode::Left => self.horizontal = self.horizontal.min(self.max_horizontal.get()).saturating_sub(12),
            KeyCode::Right => self.horizontal = self.horizontal.saturating_add(12).min(self.max_horizontal.get()),
            KeyCode::PageUp => self.offset = self.offset.min(self.last_offset()).saturating_sub(self.page.get().clamp(1, 8)),
            KeyCode::PageDown => self.offset = (self.offset + self.page.get().clamp(1, 8)).min(self.last_offset()),
            KeyCode::Char('u') if writable => {
                if let Some(row) = self.rows.get(self.selected) {
                    ensure!(self.rows_job.is_none() && row.undo, "undo is unavailable for this selection");
                    self.confirm = Some((ChangeAction::Undo(row.task, row.file.clone()), Input::default()));
                }
            }
            KeyCode::Char('[') if finish => self.branch_scroll = self.branch_scroll.saturating_sub(1),
            KeyCode::Char(']') if finish => self.branch_scroll = self.branch_scroll.saturating_add(1).min(
                tracker.git_tracker().map_or(0, |git| git.tasks.values().flat_map(|task| &task.protected).collect::<BTreeSet<_>>().len())),
            KeyCode::Char('m') if writable && finish => return Ok(Some(Command::Finish(EndAction::Merge, None))),
            KeyCode::Char('k') if writable && finish => return Ok(Some(Command::Finish(EndAction::Keep, None))),
            KeyCode::Char('d') if writable && finish => self.confirm = Some((ChangeAction::Discard, Input::default())),
            _ => {}
        }
        Ok(None)
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Some((_, input)) = &mut self.confirm { input.paste(text, false); }
    }

    pub fn confirmation(&self, tracker: &Tracker, width: usize, cap: usize) -> Option<(String, Vec<Line<'static>>, Cursor)> {
        let (action, text) = self.confirm.as_ref()?;
        match action {
            ChangeAction::Undo(task, path) => {
                let tracker = tracker.task_tracker(*task);
                let number = self.number(*task);
                let prefix = format!("Confirm changes · Undo task {number}");
                let source = if tracker.mode == Changes::Git {
                    tracker.tasks.get(task).and_then(|task| task.after.as_deref())
                        .map_or_else(|| "task commit".into(), |id| format!("commit {}", id.chars().take(7).collect::<String>()))
                } else { format!("t{number}-before") };
                let effect = if tracker.mode == Changes::Git { "Revert the task in a new commit" }
                    else if path.is_some() { "Restore the file to its pre-task state" }
                    else { "Restore task files to their pre-task state" };
                let label = path.as_ref().and_then(|_| self.rows.get(self.selected)).map(|row| row.label.as_str());
                let suffix = if tracker.mode == Changes::Git { format!("from {source}") }
                    else { format!("from snapshot {source}") };
                let name = label.map_or(0, |label| label.rsplit('/').next().unwrap_or(label).width() + 3);
                let (prefix, suffix) = if prefix.width() + suffix.width() + name + 7 <= width {
                    (prefix, suffix)
                } else if prefix.width() + source.width() + name + 7 <= width {
                    (prefix, source)
                } else { (format!("Undo task {number}"), source) };
                let target = label.map_or_else(String::new, |label| format!(" · {}", fit_path(label,
                    width.saturating_sub(prefix.width() + suffix.width() + 7))));
                let title = format!("{prefix}{target} · {suffix}");
                let prompt = format!("type {} › ", action.token());
                let (prefix, mut rows) = if cap == 1 {
                    let prefix = format!("{effect} · {prompt}");
                    let prefix = if prefix.width() + 1 < width { prefix } else { prompt };
                    (prefix, Vec::new())
                } else { (prompt, vec![Line::raw(effect)]) };
                let (line, cursor) = text.line(Line::raw(prefix), width, theme::plain(), true);
                let cursor = cursor.map(|column| (column, rows.len()));
                rows.push(line);
                Some((title, rows, cursor))
            }
            ChangeAction::Discard => {
                let (line, cursor) = text.line(Line::raw(format!("Type {} and enter › ", action.token())), width, theme::plain(), true);
                Some(("Discard session branch".into(), vec![line], cursor.map(|column| (column, 0))))
            }

        }
    }

    pub fn branch_summary(&self) -> Option<&str> {
        self.facts.iter().find(|fact| fact.starts_with("branch "))
            .and_then(|fact| fact.split_once(" · ").map(|(_, summary)| summary))
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        if area.is_empty() { return; }
        if self.rows_job.is_some() || self.rows.is_empty() {
            let status = if self.rows_job.is_some() { "reading…" }
                else { self.read_error.as_deref().unwrap_or("No changes recorded.") };
            frame.buffer_mut().set_stringn(area.x, area.y, status, area.width.into(), theme::dim());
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
            mouse::hit(Rect::new(area.x, y, area.width, 1),
                Target::Console(Pointer::Diff(index, format!("{} {:?}", row.task, row.file))));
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
            let changes = Line::from(if row.untracked { vec![Span::styled("untracked", theme::dim())] }
                else { row.counts.map_or_else(Vec::new, Counts::spans) });
            let right_width = changes.width();
            let prefix = label.iter().map(Span::width).sum::<usize>();
            let basename = row.label.rsplit('/').next().unwrap_or(&row.label);
            let show_changes = right_width > 0 && right_width + 7 <= width
                && (!selected || row.file.is_none() || prefix + basename.width() + right_width < width);
            if selected && row.file.is_some() && prefix + basename.width() > width {
                label.truncate(usize::from(basename.width() < width));
            }
            let prefix = label.iter().map(Span::width).sum::<usize>();
            let available = width.saturating_sub(prefix + if show_changes { right_width + 1 } else { 0 });
            label.push(Span::raw(if selected && row.file.is_some() { fit_path(&row.label, available) }
                else { row.label.clone() }));
            if show_changes {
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
        mouse::hit(area, Target::Scroll(Pane::Patch));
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
                let basename = label.rsplit('/').next().unwrap_or(label);
                let room = if detail_below { width } else { width.saturating_sub(detail.width() + 2)
                    .max(basename.width()).min(width) };
                (std::borrow::Cow::Owned(fit_path(label, room)), room)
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
        if room == 0 { return y - area.y; }
        if self.patch_job.is_some() {
            buf.set_stringn(area.x, y, "reading…", width, theme::dim());
            return y - area.y + 1;
        }
        let max = self.patch.iter().map(Line::width).max().unwrap_or(0).saturating_sub(width);
        self.max_horizontal.set(max);
        let horizontal = self.horizontal.min(max);
        super::selection::register(super::selection::Region::Patch, Rect { y, height: room as u16, ..area },
            self.offset.min(self.last_offset()), patch_document(&self.patch, horizontal).into());
        for line in self.patch.iter().skip(self.offset.min(self.last_offset())).take(room) {
            if horizontal == 0 { buf.set_line(area.x, y, line, area.width); }
            else {
                draw_scrolled_line(buf, area.x, y, line, area.width, horizontal);
            }
            y += 1;
        }
        y - area.y
    }
}

pub(super) fn fit_path(path: &str, width: usize) -> String {
    if path.width() <= width { return path.to_owned(); }
    let Some((parent, name)) = path.rsplit_once('/') else { return super::ui::head_fit(path, width); };
    if name.width() + 2 > width { return super::ui::head_fit(name, width); }
    let room = width - name.width() - 1;
    format!("{}/{name}", super::ui::head_fit(parent, room))
}

pub(super) fn protected_notice(path: &Path) -> String {
    format!("not committed: {} (protected)", path.to_string_lossy().escape_debug())
}

fn untracked_notices(outside: bool) -> Vec<String> {
    let reason = if outside {
        "No pre-edit snapshot (outside tracked folder, edited without approval)."
    } else {
        "No pre-edit snapshot was captured before this edit."
    };
    vec![reason.into(), "Diff and undo are unavailable for this file.".into()]
}

fn draw_scrolled_line(buf: &mut ratatui::buffer::Buffer, x: u16, y: u16, line: &Line<'_>, width: u16, offset: usize) {
    use unicode_segmentation::UnicodeSegmentation;
    let mut skipped = 0;
    let spans = line.spans.iter().filter_map(|span| {
        let start = span.content.grapheme_indices(true).find_map(|(index, grapheme)| {
            if skipped >= offset { return Some(index); }
            skipped += grapheme.width();
            None
        })?;
        Some(Span::styled(&span.content[start..], span.style))
    }).collect::<Vec<_>>();
    buf.set_line(x, y, &Line::from(spans).style(line.style), width);
}

fn render_patch(row: &Change, raw: &str) -> Vec<Line<'static>> {
    let preview = crate::crew::snapshot::clip_diff(raw, crate::crew::snapshot::DIFF_LIMIT);
    let multiple = row.file.is_none() && preview.lines().filter(|line| line.starts_with("diff --git ")).take(2).count() > 1;
    let mut patch = patch_lines(preview, multiple);
    if preview.len() < raw.len() { patch.push(Line::styled("Patch truncated.", theme::dim())); }
    if patch.is_empty() { patch.push(Line::styled("No patch recorded.", theme::dim())); }
    for notice in row.notices.iter().rev() {
        patch.insert(0, Line::styled(notice.clone(), theme::warn()));
    }
    if !row.hint.is_empty() {
        patch.push(Line::default());
        patch.push(Line::styled(row.hint, theme::dim()));
    }
    patch
}

fn patch_document(lines: &[Line], horizontal: usize) -> super::selection::Document {
    let mut doc = super::selection::Document::default();
    for line in lines {
        let text = line.to_string();
        if let Some(content) = text.strip_prefix(['+', '-', ' ']) {
            // The renderer skips an entire grapheme if the viewport cuts through it.
            use unicode_segmentation::UnicodeSegmentation;
            let mut skipped = 0;
            if horizontal != 0 {
                for g in text.graphemes(true) {
                    skipped += g.width();
                    if skipped >= horizontal { break; }
                }
            }
            doc.push(1 - skipped as isize, content, false);
        } else {
            // Hunk headers contain file coordinates, not file content.
            doc.skip();
        }
    }
    doc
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

fn numstat(tracker: &Tracker, before: &str, after: &str, deadline: Instant, cancelled: &AtomicBool)
    -> Option<BTreeMap<PathBuf, Option<Counts>>>
{
    if ![before, after].iter().all(|id| matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit())) {
        return None;
    }
    let output = tracker.read_git(&["diff", "--numstat", "-z", "--no-ext-diff",
        "--no-textconv", "--no-renames", before, after, "--"], &[], deadline, Some(cancelled)).ok()?;
    let root = if tracker.mode == Changes::Snapshots { Path::new("/") } else { &tracker.cwd };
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

fn store_bytes(path: &Path, deadline: Instant, cancelled: &AtomicBool) -> std::io::Result<u64> {
    if cancelled.load(Ordering::Relaxed) { return Err(std::io::ErrorKind::Interrupted.into()); }
    if Instant::now() >= deadline { return Err(std::io::ErrorKind::TimedOut.into()); }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() { return Ok(metadata.len()); }
    fs::read_dir(path)?.try_fold(0, |total, entry| Ok(total + store_bytes(&entry?.path(), deadline, cancelled)?))
}

fn facts(tracker: &Tracker, store: Option<&Path>, home: Option<&Path>, deadline: Instant, cancelled: &AtomicBool) -> Vec<String> {
    match tracker.mode {
        Changes::Snapshots => {
            let captures: usize = tracker.tasks.values()
                .map(|task| usize::from(task.before.is_some()) + usize::from(task.after.is_some())).sum();
            let mut summary = format!("{captures} snapshot{}", if captures == 1 { "" } else { "s" });
            if let Some(bytes) = store.and_then(|path| store_bytes(path, deadline, cancelled).ok()) {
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
                if let Some(count) = tracker.read_git(&["rev-list", "--count", &range], &[], deadline, Some(cancelled)).ok()
                    .and_then(|bytes| std::str::from_utf8(&bytes).ok()?.trim().parse::<usize>().ok())
                {
                    branch_found = true;
                    summary.push_str(&format!(" · {count} commit{} on {base}", if count == 1 { "" } else { "s" }));
                }
            }
            let mut facts = vec![summary];
            if branch_found && tracker.read_git(&["remote"], &[], deadline, Some(cancelled)).is_ok_and(|out| out.is_empty()) {
                facts.push("no remotes configured".into());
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

#[test]
fn patch_selection_excludes_gutter_hunk_numbers_and_markers() {
    let patch = patch_lines("diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -21,2 +21,2 @@\n-old\n+new\n  indent\n", false);
    assert_eq!(patch_document(&patch, 0).content(), "old\nnew\n indent");
    use super::selection::{self, Region, Selection};
    use crossterm::event::{MouseEvent, MouseButton::Left, MouseEventKind::*, KeyModifiers};
    let patch = [Line::raw("+界ab")];
    let mut selected = Selection::default();
    selection::begin(true, None);
    selection::register(Region::Patch, Rect::new(0, 0, 4, 1), 0, patch_document(&patch, 2).into());
    selected.finish();
    for kind in [Down(Left), Drag(Left), Up(Left)] {
        selected.handle(MouseEvent { kind, column: 0, row: 0, modifiers: KeyModifiers::NONE });
    }
    assert_eq!(selected.text(), Some("a"));
}
