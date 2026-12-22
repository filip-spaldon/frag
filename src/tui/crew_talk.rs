//! The conversation of a crew as rows: one answer per turn, the roles only as lines below it.

use super::markdown;
use super::theme::{self, accent, bold, dim, err, ok, plain, warn};
use super::ui::{head_fit, wrap_line};
use crate::cli::plain as printable;
use crate::crew::db::{Event, JobState, Kind, State};
use crate::crew::def::CrewDef;
use crate::crew::view::{Job, Turn, View};
use crate::crew::{JobId, Tokens};
use crate::model::now_ms;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

/// Rows of a long message of the user; the detail has all of it.
const MESSAGE: usize = 6;
/// Open items of one job, likewise.
const OPEN: usize = 3;

/// What can be chosen in the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Item {
    Turn(usize),
    Job(JobId),
    /// What a job left open, or the Coordinator: 0.
    Open(JobId),
}

pub(super) struct Row {
    pub line: Line<'static>,
    pub item: Option<Item>,
    /// Its text changes by itself, so it is not part of a selection.
    pub live: bool,
}

/// A role as the user reads it: `Executor`.
pub(super) fn role_name(role: &str) -> String {
    let mut chars = role.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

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

/// Without what came from the agent's cache.
pub(super) fn tokens(tokens: Tokens) -> Option<String> {
    let used = tokens.new + tokens.out;
    (used > 0).then(|| theme::token_amount(used as i64))
}

struct Rows<'a> {
    view: &'a View,
    width: usize,
    rows: Vec<Row>,
}

impl Rows<'_> {
    fn add(&mut self, item: Option<Item>, lines: impl IntoIterator<Item = Line<'static>>) {
        self.rows.extend(lines.into_iter().map(|line| Row { line, item, live: false }));
    }

    fn gap(&mut self) { if !self.rows.is_empty() { self.add(None, [Line::default()]); } }

    /// Text behind a mark, wrapped below itself.
    fn text(&mut self, item: Option<Item>, mark: &str, text: &str, style: Style, most: usize) {
        self.add(item, marked(mark, text, style, self.width, most));
    }

    fn turn(&mut self, at: usize, turn: &Turn) {
        let answer = turn.answer();
        let news = |event: &&Event| event.job.is_none() && matches!(event.kind, Kind::Error | Kind::Notice | Kind::Undo);
        if turn.messages.is_empty() && answer.is_none() && turn.jobs.is_empty() && !turn.events.iter().any(|event| news(&event)) { return; }
        self.gap();
        let item = Some(Item::Turn(at));
        for message in &turn.messages {
            self.text(item, "❯ ", &message.text, bold(), MESSAGE);
            if message.dropped { self.add(item, [Line::styled("  not sent: the crew was stopped", dim())]); }
        }
        if let Some(event) = answer {
            self.add(item, markdown::render(&printable(&event.text), "  ", self.width, plain()));
            for option in strings(event, "options") { self.text(item, "  · ", option, plain(), usize::MAX); }
        } else if turn.taken && !turn.messages.iter().any(|message| message.dropped)
            && (at + 1 < self.view.turns.len() || matches!(self.view.state, State::Idle | State::Done)) && !turn.messages.is_empty() {
            self.add(item, [Line::styled("  no answer · enter shows what was done", dim())]);
        } else if !turn.taken && self.view.state == State::Works {
            self.add(item, [Line::styled("  the crew reads this next", dim())]);
        }
        for event in turn.events.iter().filter(news) {
            let (mark, style) = if event.kind == Kind::Error { ("  ✗ ", err()) } else { ("  · ", dim()) };
            self.text(item, mark, &event.text, style, 2);
        }
        self.jobs(turn);
    }

    fn jobs(&mut self, turn: &Turn) {
        let view = self.view;
        let agent = |job: &Job| job.agent.or_else(|| view.def.roles.get(&job.job.role).map(|role| role.agent))
            .map_or("", crate::model::AgentKind::name);
        let jobs: Vec<&Job> = turn.jobs.iter().filter_map(|id| view.jobs.get(id)).collect();
        // One width for all turns, so the columns stand below each other.
        let widest = |text: &dyn Fn(&Job) -> usize| view.jobs.values().map(text).max().unwrap_or(0);
        let (names, agents) = (widest(&|job| job.job.role.width()), widest(&|job| agent(job).width()));
        for job in jobs {
            let (mark, word, style) = status(job);
            let mut text = format!("{:<names$}  {:<agents$}  ", role_name(&job.job.role), agent(job));
            let spare = self.width.saturating_sub(4 + text.width());
            text = head_fit(&text, self.width.saturating_sub(4 + word.width()));
            let mut spans = vec![Span::styled(format!("  {mark} "), style), Span::raw(text)];
            let columns = format!("{word:<9} {:>10} {:>5}", time(job).unwrap_or_default(), tokens(job.job.seen.tokens).unwrap_or_default());
            spans.push(Span::styled(if spare >= columns.trim_end().width() { columns.trim_end().to_owned() } else { word }, dim()));
            self.rows.push(Row { line: Line::from(spans), item: Some(Item::Job(job.job.id)), live: job.job.state == JobState::Runs });
        }
    }

    fn open(&mut self) {
        if self.view.open.is_empty() { return; }
        self.gap();
        self.add(None, [Line::styled("  Open", bold())]);
        for (job, items) in &self.view.open {
            let item = Some(Item::Open(*job));
            for text in items.iter().take(OPEN) { self.text(item, "  ! ", &role_name(text), warn(), 2); }
            if items.len() > OPEN { self.add(item, [Line::styled(format!("    and {} more", items.len() - OPEN), dim())]); }
        }
    }

    /// What the crew does when no line above says it.
    fn state(&mut self, word: &str) {
        let job = self.view.jobs.values().any(|job| job.job.state == JobState::Runs);
        let text = match word {
            "works" if !job => format!("◐ {} works", speaker(&self.view.def, crate::crew::def::COORDINATOR)),
            "waits" => "◌ waits for a quota".into(),
            "paused" => "■ paused · enter goes on".into(),
            "stopped" => "■ stopped: the crew's process has ended · enter goes on".into(),
            _ => return,
        };
        self.add(None, [Line::styled(format!("  {}", head_fit(&text, self.width.saturating_sub(2))), accent())]);
    }
}

pub(super) fn strings<'a>(event: &'a Event, name: &str) -> impl Iterator<Item = &'a str> {
    event.payload[name].as_array().into_iter().flatten().filter_map(|value| value.as_str())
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

/// The conversation in rows of `width`. `word`: the crew's state. `waiting`: messages on their way to the crew.
pub(super) fn rows<'a>(view: &View, word: &str, waiting: impl Iterator<Item = &'a str>, width: usize) -> Vec<Row> {
    let mut rows = Rows { view, width, rows: Vec::new() };
    for (at, turn) in view.turns.iter().enumerate() { rows.turn(at, turn); }
    let last = view.turns.last().and_then(|turn| turn.messages.last()).map(|message| message.text.as_str());
    for text in waiting.filter(|text| Some(*text) != last) {
        rows.gap();
        rows.text(None, "❯ ", text, dim(), MESSAGE);
    }
    rows.state(word);
    rows.open();
    rows.rows
}
