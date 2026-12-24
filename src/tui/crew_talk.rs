//! The conversation of a crew as rows: one answer per turn, the roles only as lines below it.

use super::{crew_motion, crew_progress, markdown, pictures};
use super::theme::{self, accent, bold, dim, err, ok, plain, warn};
use super::ui::{head_fit, wrap_line};
use crate::cli::plain as printable;
use crate::crew::db::{Event, JobState, Kind, State, Task, TaskState};
use crate::crew::def::CrewDef;
use crate::crew::images::mark;
use crate::crew::view::{Job, Turn, View};
use crate::crew::{JobId, Tokens};
use crate::model::now_ms;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use unicode_width::UnicodeWidthStr;

/// Rows of a long message of the user; the detail has all of it.
const MESSAGE: usize = 6;
/// Unfinished points of one job, a row each, likewise.
const OPEN: usize = 3;
/// Reminders of what earlier messages left open.
const OLD: usize = 3;

/// What can be chosen in the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Item {
    Turn(usize),
    Job(JobId),
    /// What a job left open, or the Coordinator: 0.
    Open(JobId),
    /// Something in the background, by its place among the crew's tasks.
    Task(usize),
}

#[derive(Clone)]
pub(super) struct Row {
    pub line: Line<'static>,
    pub item: Option<Item>,
    /// Its text changes by itself or is none, so it is not part of a selection.
    pub live: bool,
}

pub(super) use crate::crew::def::role_name;

/// `Executor (Codex)`.
pub(super) fn speaker(def: &CrewDef, role: &str) -> String {
    def.roles.get(role).map_or_else(|| role_name(role), |spec| format!("{} ({})", role_name(role), spec.agent.name()))
}

/// `40 s`, `6 min`, `1 h 5 min`.
pub(super) fn span(ms: i64) -> String {
    match ms.max(0) / 1000 {
        secs @ 0..=59 => format!("{secs} s"),
        secs @ 60..=3599 => format!("{} min", secs / 60),
        secs => format!("{} h {} min", secs / 3600, secs / 60 % 60),
    }
}

/// How a job stands, as frag sees it: mark, words, color. The role's own word is only in the detail.
pub(super) fn status(job: &Job) -> (&'static str, String, Style) {
    let files = job.job.seen.facts.changed.iter().filter(|file| file.named).count();
    let (mark, word, style) = match job.job.state {
        JobState::Queued => ("○", "queued", dim()),
        JobState::Runs => ("◐", "works", accent()),
        JobState::Waits => ("◌", "waits", accent()),
        JobState::Done => ("✓", "done", ok()),
        JobState::Partial => ("!", "partial", warn()),
        JobState::Blocked => ("✗", "blocked", err()),
        JobState::Stopped => ("■", "stopped", dim()),
    };
    let word = match (job.job.state, files) {
        (JobState::Done, 1) => "1 file".into(),
        (JobState::Done, 2..) => format!("{files} files"),
        _ => word.to_string(),
    };
    (mark, word, style)
}

pub(super) fn time(job: &Job) -> Option<String> {
    let running = job.job.state == JobState::Runs;
    Some(span(job.ended.or(running.then(now_ms))? - job.started?))
}

/// What a role does, and for how long once that is worth a word.
pub(super) fn now(doing: &crate::crew::doing::Doing) -> String {
    match doing.since.map(|since| now_ms() - since) {
        Some(ms) if ms >= 10_000 => format!("{} · {}", doing.words, span(ms)),
        _ => doing.words.clone(),
    }
}

/// Without what came from the agent's cache.
pub(super) fn tokens(tokens: Tokens) -> Option<String> {
    let used = tokens.new + tokens.out;
    (used > 0).then(|| theme::token_amount(used as i64))
}

/// Columns of the conversation in which time and tokens stand at the right.
pub(super) const COLUMNS: usize = 100;

/// The rows of the turns that are over, each with what it was made from. The window is drawn ten times a second.
#[derive(Default)]
pub(super) struct Cache(HashMap<usize, (u64, Vec<Row>)>);

struct Rows<'a> {
    view: &'a View,
    width: usize,
    /// Of the animation.
    step: usize,
    rows: Vec<Row>,
}

impl Rows<'_> {
    fn add(&mut self, item: Option<Item>, lines: impl IntoIterator<Item = Line<'static>>) {
        self.rows.extend(lines.into_iter().map(|line| Row { line, item, live: false }));
    }

    /// An empty row before something else, once.
    fn gap(&mut self) { if self.rows.last().is_some_and(|row| !row.line.spans.is_empty()) { self.add(None, [Line::default()]); } }

    /// Text behind a mark, wrapped below itself.
    fn text(&mut self, item: Option<Item>, mark: &str, text: &str, style: Style, most: usize) {
        self.add(item, marked(mark, text, style, self.width, most));
    }

    /// What the rows of a turn that is over come from. None while something of it can still change by itself; an image
    /// is loaded later.
    fn key(&self, at: usize, turn: &Turn) -> Option<u64> {
        if !self.view.is_over(at, turn) || turn.messages.iter().any(|message| !message.images.is_empty()) { return None; }
        let mut key = DefaultHasher::new();
        (self.width, at + 1 < self.view.turns.len(), at == self.view.now, self.view.state as u8, turn.events.len(), turn.events.last().map(|event| event.id)).hash(&mut key);
        for message in &turn.messages { (message.text.len(), message.dropped).hash(&mut key); }
        // The columns are as wide as the widest of all turns.
        self.columns().hash(&mut key);
        for job in turn.jobs.iter().filter_map(|id| self.view.jobs.get(id)) {
            let tokens = job.job.seen.tokens;
            (job.job.state as u8, job.started, job.ended, tokens.new, tokens.out, job.job.seen.facts.changed.len()).hash(&mut key);
        }
        Some(key.finish())
    }

    /// The widths of the names and the agents of all jobs.
    fn columns(&self) -> (usize, usize) {
        let widest = |text: &dyn Fn(&Job) -> usize| self.view.jobs.values().map(text).max().unwrap_or(0);
        (widest(&|job| job.job.role.width()), widest(&|job| self.agent(job).width()))
    }

    fn agent(&self, job: &Job) -> &'static str {
        job.agent.or_else(|| self.view.def.roles.get(&job.job.role).map(|role| role.agent)).map_or("", crate::model::AgentKind::name)
    }

    fn turn(&mut self, at: usize, turn: &Turn) {
        let answer = turn.answer();
        let news = |event: &&Event| event.job.is_none() && matches!(event.kind, Kind::Error | Kind::Notice | Kind::Undo);
        if turn.messages.is_empty() && answer.is_none() && turn.jobs.is_empty() && !turn.events.iter().any(|event| news(&event)) { return; }
        self.gap();
        let item = Some(Item::Turn(at));
        for message in &turn.messages {
            self.add(item, yours(&message.text, theme::chat_text(), self.width, MESSAGE));
            self.images(item, &message.images);
            if message.dropped { self.add(item, [Line::styled("  not sent: the crew was stopped", dim())]); }
        }
        let skills = turn.skills().into_iter().map(|(name, role)| {
            if role == crate::crew::def::COORDINATOR { name.to_owned() } else { format!("{name} ({})", role_name(role)) }
        }).collect::<Vec<_>>().join(", ");
        if !skills.is_empty() { self.text(item, "  └ ", &format!("Skills: {skills}"), dim(), 2); }
        // What waits says so right below the message.
        if answer.is_some() || turn.taken { self.gap(); }
        if let Some(event) = answer {
            self.add(item, markdown::render(&printable(&event.text), "  ", self.width, plain()));
            for option in strings(event, "options") { self.text(item, "  · ", option, plain(), usize::MAX); }
        } else if turn.taken && !turn.messages.iter().any(|message| message.dropped)
            && (at + 1 < self.view.turns.len() && !(at == self.view.now && self.view.state == State::Works) || matches!(self.view.state, State::Idle | State::Done)) && !turn.messages.is_empty() {
            let what = if turn.stopped() { "you stopped it" } else { "no answer" };
            self.add(item, [Line::styled(format!("  {what} · enter shows what was done"), dim())]);
        } else if !turn.taken && self.view.state == State::Works {
            self.add(item, [Line::styled("  the crew reads this next", dim())]);
        }
        if let Some(story) = self.view.story(at) {
            self.gap();
            self.add(item, crew_progress::story(&story, self.width));
        }
        if turn.events.iter().any(|event| news(&event)) { self.gap(); }
        for event in turn.events.iter().filter(news) {
            let (mark, style) = if event.kind == Kind::Error { ("  ✗ ", err()) } else { ("  · ", dim()) };
            self.text(item, mark, &event.text, style, 2);
        }
        if !turn.jobs.is_empty() { self.gap(); }
        self.jobs(turn);
    }

    fn images(&mut self, item: Option<Item>, of: &[(usize, PathBuf)]) {
        self.rows.extend(images(of, self.width).into_iter().map(|(line, live)| Row { line, item, live }));
    }

    fn jobs(&mut self, turn: &Turn) {
        let view = self.view;
        let jobs: Vec<&Job> = turn.jobs.iter().filter_map(|id| view.jobs.get(id)).collect();
        // One width for all turns, so the columns stand below each other.
        let (names, agents) = self.columns();
        let works = view.jobs.values().find(|job| job.job.state == JobState::Runs).map(|job| job.job.role.as_str());
        for job in jobs {
            let (mut mark, mut word, style) = status(job);
            let runs = job.job.state == JobState::Runs;
            let (mut said, mut plan) = (None, crate::crew::progress::Plan::default());
            if runs {
                plan = view.plan(job.job.id, now_ms());
                let doing = view.doing(Some(job.job.id), now_ms());
                mark = crew_motion::mark(self.step);
                (word, said) = (now(&doing), doing.said);
            } else if job.job.state == JobState::Queued && let Some(role) = works {
                word = format!("waits for {}", role_name(role));
            }
            let mut text = format!("{:<names$}  {:<agents$}  ", role_name(&job.job.role), self.agent(job));
            let columns = format!("{:>9} {:>6}", time(job).unwrap_or_default(), tokens(job.job.seen.tokens).unwrap_or_default());
            let columns = if columns.trim().is_empty() { "" } else { columns.as_str() };
            let wide = self.width.min(COLUMNS);
            // The words give way first, then the columns, then the agent.
            let room = wide.saturating_sub(4 + text.width());
            let least = word.width().min(12);
            let columns = if room >= least + 1 + columns.width() { columns } else { "" };
            let word = head_fit(&printable(&word), room.saturating_sub(columns.width() + usize::from(!columns.is_empty())).max(least));
            text = head_fit(&text, self.width.saturating_sub(4 + word.width()));
            let name = text.char_indices().nth(names + 2).map_or(text.len(), |(at, _)| at);
            let mut spans = vec![Span::styled(format!("  {mark} "), style), Span::raw(text[..name].to_owned()), Span::styled(text[name..].to_owned(), dim())];
            let gap = wide.saturating_sub(4 + text.width() + word.width() + columns.width());
            if runs { spans.extend(crew_motion::lit(&word, self.step)); } else { spans.push(Span::styled(word, dim())); }
            if !columns.is_empty() { spans.push(Span::styled(format!("{}{columns}", " ".repeat(gap)), dim())); }
            let item = Some(Item::Job(job.job.id));
            self.rows.push(Row { line: Line::from(spans), item, live: runs });
            if !plan.0.is_empty() {
                self.rows.push(Row { line: crew_progress::step(&plan, said.as_deref(), wide), item, live: true });
            } else if let Some(said) = said {
                let said = head_fit(&printable(&said), wide.saturating_sub(4));
                self.rows.push(Row { line: Line::styled(format!("    {said}"), dim()), item, live: true });
            }
        }
    }

    /// Whether what a job left open is of an earlier message than the last.
    fn old(&self, job: JobId) -> bool {
        // The Coordinator's own points are of the last message for which something of it failed.
        let of = |turn: &Turn| turn.jobs.contains(&job) || job == 0 && turn.events.iter().any(|event| event.job.is_none()
            && (event.kind == Kind::Refused || event.kind == Kind::Command && event.payload["exit"].as_i64().unwrap_or(0) != 0));
        self.view.turns.iter().rposition(of).is_some_and(|at| at + 1 < self.view.turns.len())
    }

    /// What was not finished. Its points only stand below the message they belong to; once the user has gone on, a
    /// line reminds of them.
    fn open(&mut self) {
        // Those of earlier messages stand together, only the newest of them.
        let mut before = false;
        let olds: std::collections::HashSet<JobId> = self.view.open.iter().map(|(job, _)| *job).filter(|job| self.old(*job)).collect();
        let mut left_out = olds.len().saturating_sub(OLD);
        if left_out > 0 {
            self.gap();
            self.add(None, [Line::styled(head_fit(&format!("  {} more from before these; dismiss one to see the next", left_out), self.width), dim())]);
            before = true;
        }
        for (job, items) in &self.view.open {
            let old = olds.contains(job);
            if old && left_out > 0 { left_out -= 1; continue; }
            let item = Some(Item::Open(*job));
            let role = self.view.jobs.get(job).map_or(crate::crew::def::COORDINATOR, |job| job.job.role.as_str());
            let points = points(items, role);
            if !(old && before) { self.gap(); }
            before = old;
            let count = if old { format!(": {}", super::ui::plural(points.len(), "point", "points")) } else { String::new() };
            let head = format!("Not finished{count}");
            let about = head_fit(&format!(" · {} · ↑ to read or dismiss", role_name(role)), self.width.saturating_sub(2 + head.width()));
            self.add(item, [Line::from(vec![Span::styled("! ", warn().patch(bold())), Span::styled(head, warn()), Span::styled(about, dim())])]);
            if old { continue; }
            for text in points.iter().take(OPEN) {
                let text = printable(text).replace(['\n', '\t'], " ");
                self.add(item, [Line::from(vec![Span::styled("  - ", dim()), Span::raw(head_fit(&text, self.width.saturating_sub(4)))])]);
            }
            if points.len() > OPEN { self.add(item, [Line::styled(format!("    and {} more", points.len() - OPEN), dim())]); }
        }
    }

    /// What still runs in the background, whichever message it was started for.
    /// One that frag could not stop is told until the user goes on. `alive`: the crew has a process.
    fn tasks(&mut self, alive: bool) {
        let wrote = self.view.turns.iter().rev().find_map(|turn| turn.messages.last()).map_or(0, |message| message.at);
        let runs = |task: &&Task| !task.in_turn && if task.may_run { task.ended.is_none_or(|at| at >= wrote) } else { alive && task.state == TaskState::Works };
        if self.view.tasks.iter().any(|task| runs(&task)) { self.gap(); }
        for (at, task) in self.view.tasks.iter().enumerate().filter(|(_, task)| runs(task)) {
            let word = if task.may_run { "may still run".into() } else { span(now_ms() - task.started) };
            let about = format!("  {} · in the background · {word}", role_name(&task.role));
            let line = printable(task.line.trim()).replace(['\n', '\t'], " ");
            let line = head_fit(&line, self.width.saturating_sub(4 + about.width()).max(8));
            let about = head_fit(&about, self.width.saturating_sub(4 + line.width()));
            let line = Line::from(vec![Span::styled("  ↻ ", accent()), Span::raw(line), Span::styled(about, dim())]);
            self.rows.push(Row { line, item: Some(Item::Task(at)), live: true });
        }
    }

    /// What the crew does when no line above says it.
    fn state(&mut self, word: &str) {
        let job = self.view.jobs.values().any(|job| job.job.state == JobState::Runs);
        let text: String = match word {
            "works" if !job => {
                self.gap();
                let room = self.view.only_room();
                let head = format!("  {} {}  ", crew_motion::mark(self.step), speaker(&self.view.def, room.unwrap_or(crate::crew::def::COORDINATOR)));
                let doing = self.view.doing(None, now_ms());
                let words = if room.is_some() { "makes room in its context".into() } else { now(&doing) };
                let words = head_fit(printable(&words).as_ref(), self.width.min(COLUMNS).saturating_sub(head.width()));
                let mut spans = vec![Span::styled(head, accent())];
                spans.extend(crew_motion::lit(&words, self.step));
                self.rows.push(Row { line: Line::from(spans), item: None, live: true });
                if let Some(said) = doing.said.filter(|_| room.is_none()) {
                    let said = head_fit(&printable(&said), self.width.min(COLUMNS).saturating_sub(4));
                    self.rows.push(Row { line: Line::styled(format!("    {said}"), dim()), item: None, live: true });
                }
                return;
            }
            "waits" => "◌ waits for a quota".into(),
            "paused" => "■ paused · enter goes on".into(),
            "stopped" => "■ stopped: the crew's process has ended · enter goes on".into(),
            _ => return,
        };
        self.gap();
        self.add(None, [Line::styled(format!("  {}", head_fit(&text, self.width.saturating_sub(2))), accent())]);
    }
}

pub(super) fn strings<'a>(event: &'a Event, name: &str) -> impl Iterator<Item = &'a str> {
    event.payload[name].as_array().into_iter().flatten().filter_map(|value| value.as_str())
}

/// The open items of a role without what their head says already.
pub(super) fn points<'a>(items: &'a [String], role: &str) -> Vec<&'a str> {
    let mut points: Vec<&str> = items.iter().map(|item| {
        let text = item.strip_prefix(role).and_then(|rest| rest.strip_prefix(": ")).unwrap_or(item);
        ["partial: ", "blocked: ", "not done: "].iter().find_map(|word| text.strip_prefix(word)).unwrap_or(text)
    }).collect();
    // The word alone tells nothing beside what was not done.
    let word = |text: &str| matches!(text, "partial" | "blocked");
    if points.iter().any(|text| !word(text)) { points.retain(|text| !word(text)); }
    for text in &mut points {
        if word(text) { *text = if *text == "partial" { "it did not say whether all of it is done" } else { "blocked; it did not say why" }; }
    }
    points
}

/// The user's own words.
pub(super) fn yours(text: &str, style: Style, width: usize, most: usize) -> Vec<Line<'static>> {
    marked("❯ ", text, style, width, most).into_iter().map(|line| line.style(theme::chat_user())).collect()
}

/// The images of a message below it, each with its picture where the terminal draws them, and whether a line is of that.
pub(super) fn images(of: &[(usize, PathBuf)], width: usize) -> Vec<(Line<'static>, bool)> {
    let mut lines = Vec::new();
    for (number, path) in of {
        lines.push((Line::styled(format!("  └ {}", mark(*number)), dim()), false));
        let Some(picture) = pictures::framed(path, width.saturating_sub(4)) else { continue };
        lines.extend(picture.into_iter().map(|mut line| {
            line.spans.insert(0, Span::raw("    "));
            (line, true)
        }));
    }
    lines
}

/// A head with a line up to what stands at its end.
pub(super) fn ruled(mut head: Vec<Span<'static>>, end: &str, width: usize) -> Line<'static> {
    let used: usize = head.iter().map(Span::width).sum();
    let end = if end.is_empty() { String::new() } else { format!(" {end}") };
    let rule = width.saturating_sub(used + 1 + end.width());
    if rule > 0 { head.extend([Span::styled(format!(" {}", "─".repeat(rule)), theme::line()), Span::styled(end, dim())]); }
    Line::from(head)
}

/// Text behind a mark, wrapped below itself, in at most `most` rows.
pub(super) fn marked(mark: &str, text: &str, style: Style, width: usize, most: usize) -> Vec<Line<'static>> {
    let (indent, text) = (mark.width(), printable(text.trim_end()));
    let room = width.saturating_sub(indent);
    let mut rows: Vec<Line> = text.split('\n').flat_map(|line| wrap_line(&Line::styled(line.replace('\t', "    "), style), room)).collect();
    if rows.len() > most {
        rows.truncate(most);
        rows.push(Line::styled("…", dim()));
    }
    let marks = if mark.starts_with('❯') { accent().patch(bold()) } else { style };
    rows.into_iter().enumerate().map(|(n, row)| {
        let mut spans = vec![Span::styled(if n == 0 { mark.to_owned() } else { " ".repeat(indent) }, marks)];
        spans.extend(row.spans.into_iter().map(|span| { let own = style.patch(span.style); span.style(own) }));
        Line::from(spans)
    }).collect()
}

/// The conversation in rows of `width`. `word`: the crew's state. `alive`: it has a process. `waiting`: messages on their way to the crew.
pub(super) fn rows<'a>(view: &View, (word, alive): (&str, bool), waiting: impl Iterator<Item = (&'a str, Vec<(usize, PathBuf)>)>, width: usize, cache: &mut Cache) -> Vec<Row> {
    let new = || Rows { view, width, step: crew_motion::step(), rows: Vec::new() };
    let mut rows = new();
    for (at, turn) in view.turns.iter().enumerate() {
        let key = rows.key(at, turn);
        let made = match (key, cache.0.get(&at)) {
            (Some(key), Some((known, made))) if *known == key => made.clone(),
            _ => {
                let mut part = new();
                part.turn(at, turn);
                if let Some(key) = key { cache.0.insert(at, (key, part.rows.clone())); }
                part.rows
            }
        };
        if !made.is_empty() { rows.gap(); }
        rows.rows.extend(made);
    }
    let last = view.turns.last().and_then(|turn| turn.messages.last()).map(|message| message.text.as_str());
    for (text, images) in waiting.filter(|(text, _)| Some(*text) != last) {
        rows.gap();
        rows.add(None, yours(text, dim(), width, MESSAGE));
        rows.images(None, &images);
    }
    if rows.rows.is_empty() && matches!(word, "idle" | "") {
        rows.text(None, "  ", "Write what you want done. Small things the Coordinator does itself, larger work goes to the roles.", dim(), usize::MAX);
        rows.gap();
        rows.text(None, "  ", "/roles shows who is in this crew.", dim(), usize::MAX);
    }
    rows.tasks(alive);
    rows.state(word);
    rows.open();
    rows.rows
}
