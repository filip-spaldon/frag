//! The conversation of a crew as rows: one answer per turn, the roles only as lines below it.

use super::{crew_motion, crew_progress, markdown, pictures};
use super::theme::{self, accent, bold, dim, err, ok, plain, warn};
use super::ui::{head_fit, wrap_line};
use crate::cli::plain as printable;
use crate::crew::db::{Event, JobState, Kind, State, Task, TaskState};
use crate::crew::images::mark;
use crate::crew::progress::{Part, Story};
use crate::crew::view::{Job, Turn, Turned, View};
use crate::crew::{JobId, Tokens};
use crate::model::now_ms;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::collections::{BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::path::PathBuf;
use unicode_width::UnicodeWidthStr;

/// Rows of a long message of the user; the detail has all of it.
const MESSAGE: usize = 6;

/// What can be chosen in the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Item {
    /// All of a turn.
    Turn(usize),
    /// The line that says how a turn went. It unfolds in place.
    Went(usize),
    /// The line for the notes of a turn that are not shown. They unfold in place.
    Notes(usize),
    /// What the Coordinator did itself in a turn.
    Own(usize),
    /// A long message, by its event.
    Message(i64),
    Job(JobId),
    /// What a job left open, or the Coordinator: 0. It unfolds in place.
    Open(JobId),
    /// Something in the background, by its place among the crew's tasks.
    Task(usize),
    /// A task of the queue, by its number.
    Next(i64),
}

#[derive(Clone)]
pub(super) struct Row {
    pub line: Line<'static>,
    pub item: Option<Item>,
    /// Its text changes by itself or is none, so it is not part of a selection.
    pub live: bool,
    /// The names of files in the line, by their columns: a click shows the file.
    pub files: Vec<(Range<usize>, PathBuf)>,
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
    let files = job.job.seen.facts.changed.len();
    let (mark, word, style) = match job.job.state {
        JobState::Queued => ("○", "queued", dim()),
        JobState::Runs => (super::crew_motion::mark(0), "works", accent()),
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

/// `21:04`, with the date when it was not today.
pub(super) fn time_of(at: i64) -> String {
    let day = |ms| chrono::DateTime::from_timestamp_millis(ms).map(|time| time.with_timezone(&chrono::Local));
    match (day(at), day(now_ms())) {
        (Some(time), Some(now)) if time.date_naive() == now.date_naive() => time.format("%H:%M").to_string(),
        _ => theme::date_time(at),
    }
}

/// The time and tokens of a job as they stand at the right.
fn cost(job: &Job) -> String { columns(time(job), job.job.seen.tokens) }

pub(super) fn columns(time: Option<String>, used: Tokens) -> String {
    let columns = format!("{:>9} {:>6}", time.unwrap_or_default(), tokens(used).unwrap_or_default());
    if columns.trim().is_empty() { String::new() } else { columns }
}

/// The points left open, each job's with the turn it belongs to. The Coordinator's own are of the last turn in which something of
/// it failed, else, as those of a background task, of the last one with a line for them.
fn left(view: &View) -> Vec<(usize, JobId, Vec<&str>)> {
    let failed = |event: &Event| event.job.is_none()
        && (event.kind == Kind::Refused || event.kind == Kind::Command && event.payload["exit"].as_i64().unwrap_or(0) != 0);
    view.open.iter().map(|(job, items)| {
        let of = view.turns.iter().rposition(|turn| turn.jobs.contains(job) || *job == 0 && turn.events.iter().any(failed));
        let role = view.jobs.get(job).map_or(crate::crew::def::COORDINATOR, |job| job.job.role.as_str());
        let over = |went: bool| view.turns.iter().enumerate().rposition(|(at, turn)| view.is_over(at, turn) && (!went || view.story(at).is_some()));
        (of.or_else(|| over(true)).or_else(|| over(false)).unwrap_or(0), *job, points(items, role))
    }).collect()
}

/// Without what came from the agent's cache.
pub(super) fn tokens(tokens: Tokens) -> Option<String> {
    let used = tokens.new + tokens.out;
    (used > 0).then(|| theme::token_amount(used as i64))
}

/// Columns of the conversation in which time and tokens stand at the right.
pub(super) const COLUMNS: usize = 100;
/// From this width on a job says when it began.
const CLOCK: usize = 60;

/// The rows of the turns that are over, each with what it was made from. The window is drawn ten times a second.
#[derive(Default)]
pub(super) struct Cache(HashMap<usize, (u64, Vec<Row>)>);

pub(super) struct Rows<'a> {
    pub(super) view: &'a View,
    /// What the crew does, in a word.
    pub(super) word: &'a str,
    pub(super) width: usize,
    /// Of the animation.
    pub(super) step: usize,
    /// The turns whose line "How it went" is unfolded, by their id.
    unfolded: &'a BTreeSet<i64>,
    /// The turns whose notes the user unfolded, by their id.
    pub(super) notes: &'a BTreeSet<i64>,
    /// The jobs whose points that were left open are unfolded.
    points: &'a BTreeSet<JobId>,
    /// What was left open, with the turn it is of.
    open: &'a [(usize, JobId, Vec<&'a str>)],
    pub(super) rows: Vec<Row>,
}

impl Rows<'_> {
    pub(super) fn add(&mut self, item: Option<Item>, lines: impl IntoIterator<Item = Line<'static>>) {
        self.rows.extend(lines.into_iter().map(|line| Row { line, item, live: false, files: Vec::new() }));
    }

    /// An empty row before something else, once.
    pub(super) fn gap(&mut self) { if self.rows.last().is_some_and(|row| !row.line.spans.is_empty()) { self.add(None, [Line::default()]); } }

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
        (turn.id(), self.shows(turn), turn.id().is_some_and(|id| self.notes.contains(&id)), self.is_older(at, turn)).hash(&mut key);
        // The times of an earlier day have a date.
        chrono::Local::now().date_naive().hash(&mut key);
        for (_, job, points) in self.open.iter().filter(|(of, ..)| *of == at) { (job, points, self.points.contains(job)).hash(&mut key); }
        for job in turn.jobs.iter().filter_map(|id| self.view.jobs.get(id)) {
            let tokens = job.job.seen.tokens;
            (job.job.state as u8, job.started, job.ended, tokens.new, tokens.out, job.job.seen.facts.changed.len()).hash(&mut key);
        }
        Some(key.finish())
    }

    /// Whether the line "How it went" of a turn is unfolded.
    fn shows(&self, turn: &Turn) -> bool { turn.id().is_some_and(|id| self.unfolded.contains(&id)) }

    /// The widths of the names and the agents of all jobs.
    pub(super) fn columns(&self) -> (usize, usize) {
        let widest = |text: &dyn Fn(&Job) -> usize| self.view.jobs.values().map(text).max().unwrap_or(0);
        (widest(&|job| self.view.def.title(&job.job.role).width()), widest(&|job| self.agent(job).width()).max(if self.view.def.solo && !self.view.jobs.is_empty() { "helper".len() } else { 0 }))
    }

    pub(super) fn agent(&self, job: &Job) -> &'static str { self.agent_of(job).map_or("", crate::model::AgentKind::name) }

    pub(super) fn agent_of(&self, job: &Job) -> Option<crate::model::AgentKind> {
        job.agent.or_else(|| self.view.def.roles.get(&job.job.role).map(|role| role.agent))
    }

    fn turn(&mut self, at: usize, turn: &Turn) {
        let answer = turn.answer();
        let news = |event: &&Event| event.job.is_none() && matches!(event.kind, Kind::Error | Kind::Notice | Kind::Undo) && Turned::of(event).is_none();
        if turn.messages.is_empty() && answer.is_none() && turn.jobs.is_empty() && !turn.events.iter().any(|event| news(&event) || Turned::of(event).is_some()) { return; }
        self.gap();
        for message in &turn.messages {
            let mut lines = yours(&message.text, theme::chat_text(), self.width, MESSAGE, &time_of(message.at));
            // Its last row stands for the rest and leads there.
            let rest = if lines.len() > MESSAGE { lines.pop() } else { None };
            self.add(None, lines);
            self.add(Some(Item::Message(message.id)), rest);
            self.images(None, &message.images);
            if let Some(comes) = &message.comes { self.add(None, [Line::styled(format!("  came at its time: {comes}"), dim())]); }
            if let Some(role) = &message.added {
                let who = if role == crate::crew::def::COORDINATOR { String::new() } else { format!(": {}", self.view.title_in(Some(turn), role)) };
                self.add(None, [Line::styled(format!("  └ added to the current work{who}"), dim())]);
            }
            if message.split { self.add(None, [Line::styled("  └ a part of an earlier message", dim())]); }
            if let Some(at) = message.written { self.add(None, [Line::styled(format!("  └ waited since {}", time_of(at)), dim())]); }
            if message.dropped { self.add(None, [Line::styled(format!("  not sent: the {} was stopped", self.view.def.whole()), dim())]); }
        }
        let skills = turn.skills().into_iter().map(|(name, role)| {
            if role == crate::crew::def::COORDINATOR { name.to_owned() } else { format!("{name} ({})", self.view.title_in(Some(turn), role)) }
        }).collect::<Vec<_>>().join(", ");
        if !skills.is_empty() { self.text(None, "  └ ", &format!("Skills: {skills}"), dim(), 2); }
        let course = turn.taken && self.course(at, turn);
        // What waits says so right below the message.
        if answer.is_some() || turn.taken { self.gap(); }
        // What was left open always has a line.
        let left = || self.open.iter().any(|(of, ..)| *of == at) && self.view.is_over(at, turn);
        let story = self.view.story(at).or_else(|| left().then(Story::default));
        if let Some(event) = answer {
            if course { self.answer_head(if event.kind == Kind::Question { "Question" } else { "Answer" }, event.at); }
            self.add(None, markdown::render(&printable(&event.text), "  ", self.width, plain()));
            for option in strings(event, "options") { self.text(None, "  · ", option, plain(), usize::MAX); }
        } else if turn.taken && !turn.messages.iter().any(|message| message.dropped)
            && (story.is_some() || at != self.view.now && at + 1 < self.view.turns.len() || matches!(self.view.state, State::Idle | State::Done)) && !turn.messages.is_empty() {
            let what = if turn.stopped() { "you stopped it" } else { "no answer" };
            // The line below leads to what was done, if there is one.
            let (item, rest) = if story.is_some() { (None, "") } else { (Some(Item::Turn(at)), " · enter shows what was done") };
            self.add(item, [Line::styled(format!("  {what}{rest}"), dim())]);
        } else if !turn.taken && self.view.state == State::Works {
            let who = if self.view.def.solo { self.view.def.lead() } else { "the crew".into() };
            self.add(None, [Line::styled(format!("  {who} reads this next"), dim())]);
        }
        if turn.events.iter().any(|event| news(&event)) { self.gap(); }
        for event in turn.events.iter().filter(news) {
            let (mark, style) = if event.kind == Kind::Error { ("  ✗ ", err()) } else { ("  · ", dim()) };
            self.text(None, mark, &event.text, style, 2);
        }
        if let Some(story) = story {
            self.gap();
            self.went(at, &story);
        }
        for (event, now) in turn.events.iter().filter_map(|event| Some((event, Turned::of(event)?))) { self.turned(event.at, &now); }
    }

    /// A line across the conversation where the session became Solo or a crew: who works above it and below it is not the same.
    fn turned(&mut self, at: i64, now: &Turned) {
        self.gap();
        let title = if now.solo { " Now Solo".to_owned() } else { format!(" Now crew {}", now.name) };
        self.add(None, [ruled_in(vec![Span::styled(title, bold())], &time_of(at), self.width, theme::line())]);
        self.text(None, "  ", now.text, dim(), 3);
    }

    /// One line for the work behind an answer. Unfolded, a row for each job, a line for what each left open and the way to all of it.
    fn went(&mut self, at: usize, story: &Story) {
        let left = self.open;
        let left = || left.iter().filter(|(of, ..)| *of == at);
        let points = left().map(|(.., points)| points.len()).sum();
        let unfolded = self.shows(&self.view.turns[at]);
        self.add(Some(Item::Went(at)), [crew_progress::went(story, points, unfolded, self.width)]);
        if !unfolded { return; }
        let view = self.view;
        let who = |part: &Part| match part.job.and_then(|id| view.jobs.get(&id)) {
            Some(job) => self.agent(job),
            None if view.solo_in(view.turns.get(at)) => "",
            None => view.agent_in(view.turns.get(at), &part.role).map_or("", crate::model::AgentKind::name),
        };
        let title = |part: &Part| part.agent.map_or_else(|| view.title_in(view.turns.get(at), &part.role), |agent| agent.name().into());
        let widest = |text: &dyn Fn(&Part) -> usize| story.parts.iter().map(text).max().unwrap_or(0);
        let widths = (widest(&|part| title(part).width()), widest(&|part| who(part).width()));
        let mut rows = Vec::new();
        for part in &story.parts {
            let job = part.job.and_then(|id| view.jobs.get(&id));
            let failed = part.tests.last().is_some_and(|(_, exit)| *exit != 0);
            let (mark, word, style) = match job.map(|job| (status(job), job.job.state)) {
                None => ("·", None, dim()),
                Some(((_, _, _), JobState::Done)) if failed => ("!", None, warn()),
                Some(((mark, _, style), JobState::Done)) => (mark, None, style),
                Some(((mark, word, style), _)) => (mark, Some(word), style),
            };
            let clock = chrono::DateTime::from_timestamp_millis(part.at).map(|at| at.with_timezone(&chrono::Local).format("%H:%M  ").to_string());
            let clock = clock.filter(|_| self.width >= CLOCK).unwrap_or_default();
            let lead = vec![Span::styled(format!("    {clock}"), dim()), Span::styled(format!("{mark} "), style)];
            let line = self.line(lead, (&title(part), who(part)), widths, &job.map_or_else(|| columns(Some(part.took).filter(|ms| *ms >= 1000).map(span), part.tokens), cost), 12, |room| crew_progress::did(part, word.as_deref(), room));
            rows.push((Some(part.job.map_or(Item::Own(at), Item::Job)), line));
        }
        for (_, job, points) in left() {
            let role = view.jobs.get(job).map_or(crate::crew::def::COORDINATOR, |job| job.job.role.as_str());
            let head = format!("{} not finished", super::ui::plural(points.len(), "point", "points"));
            let about = head_fit(&format!(" · {}", view.title_in(view.turns.get(at), role)), self.width.saturating_sub(8 + head.width()));
            let open = self.points.contains(job);
            let item = Some(Item::Open(*job));
            rows.push((item, Line::from(vec![Span::raw(if open { "    ▾ " } else { "    ▸ " }), Span::styled("! ", warn().patch(bold())), Span::styled(head, warn()), Span::styled(about, dim())])));
            if !open { continue; }
            for text in points { rows.extend(marked("        - ", &text.replace(['\n', '\t'], " "), plain(), self.width, usize::MAX).into_iter().map(|line| (item, line))); }
        }
        rows.push((Some(Item::Turn(at)), Line::raw(head_fit(&format!("    Whole conversation of the {}", view.def.whole()), self.width))));
        for (item, line) in rows { self.add(item, [line]); }
    }

    /// The row of a role: a mark, its name and agent, its words in what is left of the row, and at the right its time and tokens.
    /// The words give way first, down to `least`, then the columns, then the agent.
    pub(super) fn line(&self, lead: Vec<Span<'static>>, (name, agent): (&str, &str), (names, agents): (usize, usize), columns: &str, least: usize, words: impl Fn(usize) -> Vec<Span<'static>>) -> Line<'static> {
        let wide = self.width.min(COLUMNS);
        let used = |spans: &[Span]| spans.iter().map(Span::width).sum::<usize>();
        let mut spans = lead;
        let before = used(&spans);
        let text = format!("{name:<names$}  {agent:<agents$}  ");
        let room = wide.saturating_sub(before + text.width());
        let beside = room.saturating_sub(columns.width() + 1);
        // Nothing of the columns shows before a part of them does.
        let (words, columns) = Some(words(beside)).filter(|words| beside >= least && !columns.is_empty() && used(words) <= beside).map_or_else(|| (words(room.max(least)), ""), |words| (words, columns));
        let text = head_fit(&text, self.width.saturating_sub(before + used(&words)));
        let name = text.char_indices().nth(names + 2).map_or(text.len(), |(at, _)| at);
        spans.extend([Span::raw(text[..name].to_owned()), Span::styled(text[name..].to_owned(), dim())]);
        spans.extend(words);
        if !columns.is_empty() { spans.push(Span::styled(format!("{}{columns}", " ".repeat(wide.saturating_sub(used(&spans) + columns.width()))), dim())); }
        Line::from(spans)
    }

    fn images(&mut self, item: Option<Item>, of: &[(usize, PathBuf)]) {
        self.rows.extend(images(of, self.width).into_iter().map(|(line, live)| Row { line, item, live, files: Vec::new() }));
    }

    /// What still runs in the background, whichever message it was started for.
    /// One that frag could not stop is told until the user goes on. `alive`: the crew has a process.
    fn tasks(&mut self, alive: bool) {
        let wrote = self.view.turns.iter().rev().find_map(|turn| turn.messages.last()).map_or(0, |message| message.at);
        let runs = |task: &&Task| !task.in_turn && if task.may_run { task.ended.is_none_or(|at| at >= wrote) } else { alive && task.state == TaskState::Works };
        if self.view.tasks.iter().any(|task| runs(&task)) { self.gap(); }
        for (at, task) in self.view.tasks.iter().enumerate().filter(|(_, task)| runs(task)) {
            let word = if task.may_run { "may still run".into() } else { span(now_ms() - task.started) };
            let about = format!("  {} · in the background · {word}", self.view.def.title(&task.role));
            let line = printable(task.line.trim()).replace(['\n', '\t'], " ");
            let line = head_fit(&line, self.width.saturating_sub(4 + about.width()).max(8));
            let about = head_fit(&about, self.width.saturating_sub(4 + line.width()));
            let line = Line::from(vec![Span::styled("  ↻ ", accent()), Span::raw(line), Span::styled(about, dim())]);
            self.rows.push(Row { line, item: Some(Item::Task(at)), live: true, files: Vec::new() });
        }
    }

    /// What the crew does when no line above says it.
    fn state(&mut self, word: &str) {
        // Its line leads to all that is done, while it is done.
        let at = self.view.now;
        let item = self.view.turns.get(at).filter(|turn| turn.taken && !self.view.is_over(at, turn)).map(|_| Item::Turn(at));
        let job = self.view.jobs.values().any(|job| job.job.state == JobState::Runs);
        let text: String = match word {
            // It has a row with the roles.
            "works" if self.leads() && self.view.turns.get(at).is_some_and(|turn| !self.works(at, turn).is_empty()) => return,
            "works" if !job => {
                self.gap();
                let room = self.view.only_room();
                let head = format!("  {} {}  ", crew_motion::mark(self.step), self.view.def.speaker(room.unwrap_or(crate::crew::def::COORDINATOR)));
                let doing = self.view.doing(None, now_ms());
                let words = if room.is_some() { "makes room in its context".into() } else { now(&doing) };
                let words = head_fit(printable(&words).as_ref(), self.width.min(COLUMNS).saturating_sub(head.width()));
                let mut spans = vec![Span::styled(head, accent())];
                spans.extend(crew_motion::lit(&words, self.step));
                let item = item.filter(|_| room.is_none());
                self.rows.push(Row { line: Line::from(spans), item, live: true, files: Vec::new() });
                return;
            }
            // The question stands below; this leads to what was done before it.
            "needs you" if item.is_some() && !job => "◌ waits for your answer".into(),
            "waits" => "◌ waits for a quota".into(),
            "paused" => "■ paused · enter goes on".into(),
            "stopped" => format!("■ stopped: the {}'s process has ended · enter goes on", self.view.def.whole()),
            _ => return,
        };
        self.gap();
        self.add(item, [Line::styled(format!("  {}", head_fit(&text, self.width.saturating_sub(2))), accent())]);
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

/// The user's own words, and at the right of the first row when they came, if there is room.
pub(super) fn yours(text: &str, style: Style, width: usize, most: usize, time: &str) -> Vec<Line<'static>> {
    let time = if width >= 30 { time } else { "" };
    let room = if time.is_empty() { width } else { width.saturating_sub(time.width() + 2) };
    let mut lines = marked("❯ ", text, style, room, most);
    if let Some(first) = lines.first_mut().filter(|_| !time.is_empty()) {
        let gap = width.saturating_sub(first.width() + time.width());
        first.spans.extend([Span::raw(" ".repeat(gap)), Span::styled(time.to_owned(), dim())]);
    }
    lines.into_iter().map(|line| line.style(theme::chat_user())).collect()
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
pub(super) fn ruled(head: Vec<Span<'static>>, end: &str, width: usize) -> Line<'static> { ruled_in(head, end, width, theme::line()) }

pub(super) fn ruled_in(mut head: Vec<Span<'static>>, end: &str, width: usize, style: Style) -> Line<'static> {
    let used: usize = head.iter().map(Span::width).sum();
    let end = if end.is_empty() { String::new() } else { format!(" {end}") };
    let rule = width.saturating_sub(used + 1 + end.width());
    if rule > 0 { head.extend([Span::styled(format!(" {}", "─".repeat(rule)), style), Span::styled(end, dim())]); }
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

/// The conversation in rows of `width`. `word`: the crew's state. `alive`: it has a process. `waiting`: messages on their way to the crew. `unfolded`: turns that show how they went.
/// `notes`: turns whose notes the user unfolded. `points`: jobs that show what they left open.
/// `queue`: also the tasks that wait, unless their own list is open.
pub(super) fn rows<'a>(view: &View, (word, alive, queue): (&str, bool, bool), waiting: impl Iterator<Item = (&'a str, Vec<(usize, PathBuf)>)>, width: usize, (unfolded, notes, points): (&BTreeSet<i64>, &BTreeSet<i64>, &BTreeSet<JobId>), cache: &mut Cache) -> Vec<Row> {
    let open = left(view);
    let new = || Rows { view, word, width, step: crew_motion::step(), unfolded, notes, points, open: &open, rows: Vec::new() };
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
    // The crew has it, but the window does not know yet that the command is done.
    let known = |text: &str| view.queue.arrived.iter().any(|arrived| arrived.task.text == text) || view.queue.tasks.iter().any(|task| task.text == text);
    rows.arrived();
    for (text, images) in waiting.filter(|(text, _)| Some(*text) != last && !known(text)) {
        rows.gap();
        rows.add(None, yours(text, dim(), width, MESSAGE, ""));
        rows.images(None, &images);
    }
    if rows.rows.is_empty() && matches!(word, "idle" | "") {
        let (what, more) = if view.def.solo {
            let helpers: Vec<String> = view.def.helpers().map(|(name, _)| view.def.called(name)).collect();
            (format!("Write what you want done. {} works on it and calls {} when that is worth it or you ask for it.", view.def.lead(), crate::crew::def::listed(&helpers)), "/agent, /model and /effort change them at any time.")
        } else {
            ("Write what you want done. Small things the Coordinator does itself, larger work goes to the roles.".into(), "/roles shows who is in this crew.")
        };
        rows.text(None, "  ", &what, dim(), usize::MAX);
        rows.gap();
        rows.text(None, "  ", more, dim(), usize::MAX);
    }
    rows.tasks(alive);
    rows.state(word);
    if queue { rows.next_tasks(); }
    rows.rows
}
