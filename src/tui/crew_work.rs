//! The way to an answer, above it: what the roles wrote as they worked, and what each did or does now.

use super::{crew_motion, crew_progress, markdown};
use super::crew_talk::{COLUMNS, Item, Row, Rows, columns, now, ruled_in, status, time_of};
use super::theme::{self, bold, dim, plain, warn};
use super::ui::{head_fit, plural};
use crate::cli::plain as printable;
use crate::crew::db::{JobState, Kind};
use crate::crew::def::{Access, COORDINATOR};
use crate::crew::progress::{Edit, Part, Work, lines};
use crate::crew::subagents::Subagent;
use crate::crew::view::{Job, Turn};
use crate::crew::Tokens;
use crate::model::{AgentKind, now_ms};
use ratatui::text::{Line, Span};
use std::ops::Range;
use std::path::PathBuf;
use unicode_width::UnicodeWidthStr;

/// Notes of the last message that stand open; the older ones are behind a line.
const NOTES: usize = 6;
/// Rows for the names of a role's files.
const FILE_ROWS: usize = 2;
/// Rows for the subagents of a role.
const SUBAGENTS: usize = 4;
/// From this width on the notes stand in columns.
const WIDE: usize = 60;

/// `4 files +142 -18`.
fn amount(files: &[Edit]) -> Vec<Span<'static>> {
    let mut spans = vec![Span::raw(plural(files.len(), "file", "files"))];
    spans.extend(counted(lines(files.iter())));
    spans
}

fn counted(lines: Option<(u64, u64)>) -> Vec<Span<'static>> {
    lines.map_or_else(Vec::new, |(added, removed)| vec![Span::styled(format!(" +{added}"), theme::added()), Span::styled(format!(" -{removed}"), theme::removed())])
}

pub(super) fn subagent_name(one: &Subagent) -> String { if one.name.trim().is_empty() { "subagent".into() } else { one.name.split_whitespace().collect::<Vec<_>>().join(" ") } }

/// Not every agent has a tool that runs as long as its subagents do.
fn at_work(doing: &crate::crew::doing::Doing, work: &Work) -> String {
    if doing.words == "thinks" && work.subagents.iter().any(|one| one.ended.is_none()) { "works with a subagent".into() } else { now(doing) }
}

pub(super) fn subagent_words(one: &Subagent) -> String {
    match (one.ended, one.ok) {
        (None, _) => now(&one.doing),
        (_, Some(true)) => "done".into(),
        (_, Some(false)) => "failed".into(),
        // Its agent did not say how.
        _ => "ended".into(),
    }
}

pub(super) fn subagent_mark(one: &Subagent, step: usize) -> (&'static str, ratatui::style::Style) {
    match (one.ended, one.ok) {
        (None, _) => (crew_motion::mark(step), theme::accent()),
        (_, Some(true)) => ("✓", theme::ok()),
        (_, Some(false)) => ("✗", theme::err()),
        _ => ("·", dim()),
    }
}

fn width_of(spans: &[Span]) -> usize { spans.iter().map(Span::width).sum() }

/// A row of names, and where in it each name stands.
type Names = (Line<'static>, Vec<(Range<usize>, PathBuf)>);

/// The names of files with their lines, as many as fit into the rows there are.
fn names(files: &[Edit], indent: usize, width: usize) -> Vec<Names> {
    let room = width.saturating_sub(indent).max(8);
    let mut rows: Vec<Vec<Span>> = vec![Vec::new()];
    // Per name: its row, its span there and the file.
    let mut named = Vec::new();
    for (at, file) in files.iter().enumerate() {
        let fit = |room: usize| {
            let lines = counted(file.lines);
            let mut part = vec![Span::styled(head_fit(&printable(&file.name), room.saturating_sub(width_of(&lines)).max(4)), dim())];
            part.extend(lines);
            part
        };
        let part = fit(room);
        let more = files.len() - at;
        // The last row keeps room for how many are left out.
        let rest = if more > 1 { format!(" and {more} more").width() } else { 0 };
        let last = rows.len() == FILE_ROWS;
        let row = rows.last_mut().expect("there is one");
        let sep = if row.is_empty() { 0 } else { 3 };
        if row.is_empty() || width_of(row) + sep + width_of(&part) + if last { rest } else { 0 } <= room {
            if sep > 0 { row.push(Span::styled(" · ", dim())); }
            named.push((rows.len() - 1, rows[rows.len() - 1].len(), at));
            rows.last_mut().expect("there is one").extend(part);
        } else if last {
            row.push(Span::styled(format!(" and {more} more"), dim()));
            break;
        } else {
            named.push((rows.len(), 0, at));
            rows.push(if rows.len() + 1 == FILE_ROWS { fit(room - rest.min(room)) } else { part });
        }
    }
    rows.into_iter().enumerate().map(|(n, row)| {
        let places = named.iter().filter(|(of, ..)| *of == n).map(|&(_, span, file)| {
            let from = indent + width_of(&row[..span]);
            (from..from + row[span].width(), files[file].path.clone())
        }).collect();
        (Line::from_iter(std::iter::once(Span::raw(" ".repeat(indent))).chain(row)), places)
    }).collect()
}

impl Rows<'_> {
    /// The notes and the work of a turn. Whether there was something to show.
    pub(super) fn course(&mut self, at: usize, turn: &Turn) -> bool {
        let view = self.view;
        let over = view.is_over(at, turn);
        let notes = view.notes(turn);
        let work = self.works(at, turn);
        let opened = turn.id().is_some_and(|id| self.notes.contains(&id));
        let line = |open: bool, head: String, rest: Vec<Span<'static>>| {
            let mut spans = vec![Span::raw(if open { "  ▾ " } else { "  ▸ " }), Span::styled(head, bold())];
            spans.extend(rest);
            Line::from(spans)
        };
        let mut from = 0;
        if self.is_older(at, turn) {
            let files = view.edited(turn);
            if notes.is_empty() && work.is_empty() { return false; }
            self.gap();
            let mut rest = Vec::new();
            if !files.is_empty() {
                let changed: Vec<&Work> = work.iter().filter(|work| !work.files.is_empty()).collect();
                let who = if let [one] = changed[..] { format!("{} ", self.title_of(Some(turn), one)) } else { String::new() };
                rest.push(Span::styled(format!(" · {who}"), dim()));
                rest.extend(amount(&files));
            } else if notes.is_empty() {
                let branches: Vec<&str> = work.iter().flat_map(|work| &work.branches).map(String::as_str).collect();
                if !branches.is_empty() { rest.push(Span::styled(head_fit(&format!(" · {}", printable(&branches.join(", "))), self.width.saturating_sub(8)), dim())); }
            }
            let head = if notes.is_empty() { "Work".into() } else { plural(notes.len(), "note", "notes") };
            self.add(Some(Item::Notes(at)), [line(opened, head, rest)]);
            if !opened { return true; }
        } else if notes.len() > NOTES {
            let earlier = notes.len() - NOTES;
            self.gap();
            self.add(Some(Item::Notes(at)), [line(opened, plural(earlier, "earlier note", "earlier notes"), Vec::new())]);
            if !opened { from = earlier; }
        } else if !notes.is_empty() {
            self.gap();
        }
        for note in &notes[from..] { self.note(turn, note); }
        if work.is_empty() { return !notes.is_empty(); }
        self.gap();
        let wide = self.width;
        let end = if over {
            let files = view.edited(turn);
            if files.is_empty() { String::new() } else { amount(&files).iter().map(|span| span.content.as_ref()).collect() }
        } else {
            let began = turn.events.iter().find(|event| event.kind == Kind::Turn).map(|event| event.at);
            began.map(|at| super::crew_talk::span(now_ms() - at)).unwrap_or_default()
        };
        self.rows.push(Row { line: ruled_in(vec![Span::styled(" Work", bold())], &end, wide, theme::line()), item: None, live: !over, files: Vec::new() });
        for work in &work { self.worker(at, work, over); }
        if self.leads() && at == view.now && !work.iter().any(|work| work.role == COORDINATOR && (work.agent.is_none() || work.agent == view.agent_in(Some(turn), COORDINATOR))) {
            self.worker(at, &Work { role: COORDINATOR.into(), agent: None, jobs: Vec::new(), files: Vec::new(), tests: Vec::new(), branches: Vec::new(), subagents: Vec::new() }, false);
        }
        true
    }

    /// The roles that have a row for a turn: the Coordinator only once it changed or tested something.
    pub(super) fn works(&self, at: usize, turn: &Turn) -> Vec<Work> {
        let mut work = self.view.work(turn, self.view.is_over(at, turn));
        work.retain(|work| !work.jobs.is_empty() || !work.files.is_empty() || !work.tests.is_empty() || !work.branches.is_empty() || !work.subagents.is_empty());
        work
    }

    /// Whether the user has gone on from a turn that is over: then only a line stands for its notes and work.
    pub(super) fn is_older(&self, at: usize, turn: &Turn) -> bool {
        at != self.view.now && self.view.is_over(at, turn) && self.view.turns[at + 1..].iter().any(|turn| !turn.messages.is_empty())
    }

    /// Whether the Coordinator itself works now.
    pub(super) fn leads(&self) -> bool {
        let view = self.view;
        self.word == "works" && view.only_room().is_none() && !view.jobs.values().any(|job| job.job.state == JobState::Runs)
            && view.turns.get(view.now).is_some_and(|turn| turn.taken && !view.is_over(view.now, turn))
    }

    /// The widths of the names and the agents, the Coordinator's among them.
    fn widths(&self) -> (usize, usize) {
        let (names, agents) = self.columns();
        let def = &self.view.def;
        // In Solo the agent is the name.
        let solo = def.solo && !self.view.has_turned();
        let own = def.roles.get(COORDINATOR).filter(|_| !solo).map_or(0, |role| role.agent.name().width());
        let widest = if solo { def.roles.values().map(|role| role.agent.name().width()).max().unwrap_or(0) } else { COORDINATOR.width() };
        (names.max(widest), agents.max(own))
    }

    fn note(&mut self, turn: &Turn, note: &crate::crew::db::Event) {
        let agent = note.job.and_then(|job| self.view.jobs.get(&job)).map(|job| self.agent_of(job)).unwrap_or_else(|| self.view.agent_at(Some(turn), note));
        let style = agent.map_or(bold(), |agent| theme::agent(agent).patch(bold()));
        // As with the user's message there is no room for a time in a very narrow window.
        let (time, name) = (if self.width >= 30 { time_of(note.at) } else { String::new() }, self.view.title_at(Some(turn), note));
        let text = printable(note.text.trim());
        let (lead, body) = if self.width >= WIDE {
            let names = self.widths().0;
            (vec![Span::styled(format!("  {time}  "), dim()), Span::styled(format!("{name:<names$}  "), style)], text.into_owned())
        } else {
            (vec![Span::styled(if time.is_empty() { "  ".into() } else { format!("  {time} ") }, dim())], format!("{name}  {text}"))
        };
        let indent = width_of(&lead);
        let mut lead = Some(lead);
        for (at, mut line) in markdown::render(&body, "", self.width.saturating_sub(indent).max(8), plain()).into_iter().enumerate() {
            // Where the name is a part of the text it gets its color here.
            if at == 0 && self.width < WIDE && let Some(first) = line.spans.first_mut() && let Some(rest) = first.content.strip_prefix(&name).map(str::to_owned) {
                let own = first.style;
                line.spans.splice(..1, [Span::styled(name.clone(), style), Span::styled(rest, own)]);
            }
            let mut spans = lead.take().unwrap_or_else(|| vec![Span::raw(" ".repeat(indent))]);
            spans.extend(line.spans.into_iter().map(|span| { let own = line.style.patch(span.style); span.style(own) }));
            self.add(None, [Line::from(spans)]);
        }
    }

    fn title_of(&self, turn: Option<&Turn>, work: &Work) -> String { work.agent.map_or_else(|| self.view.title_in(turn, &work.role), |agent| agent.name().into()) }

    /// What a role did, or does now.
    fn worker(&mut self, at: usize, work: &Work, over: bool) {
        let view = self.view;
        let jobs: Vec<&Job> = work.jobs.iter().filter_map(|id| view.jobs.get(id)).collect();
        let find = |state: JobState| jobs.iter().rev().find(|job| job.job.state == state).copied();
        // The one that says how the role stands.
        let job = find(JobState::Runs).or_else(|| find(JobState::Waits)).or_else(|| find(JobState::Queued)).or(jobs.last().copied());
        let now = work.agent.is_none() || work.agent == view.agent_in(view.turns.get(at), COORDINATOR);
        let leads = work.role == COORDINATOR && now && at == view.now && self.leads();
        let runs = leads || job.is_some_and(|job| job.job.state == JobState::Runs);
        let state = job.map(|job| job.job.state);
        let failed = work.tests.last().is_some_and(|(_, exit)| *exit != 0);
        let (mut mark, word, mut style) = job.map_or(("·", String::new(), if leads { theme::accent() } else { dim() }), status);
        if runs { mark = crew_motion::mark(self.step); }
        if state == Some(JobState::Done) && failed { (mark, style) = ("!", warn()); }
        let item = job.map(|job| Item::Job(job.job.id)).or(leads.then_some(Item::Turn(at))).filter(|_| !over);
        let turn = view.turns.get(at);
        let title = self.title_of(turn, work);
        let agent = match job {
            // In Solo the name is the agent already.
            Some(job) if view.solo_in(turn) && self.agent(job) == title => "helper",
            Some(job) => self.agent(job),
            None if view.solo_in(turn) => "",
            None => view.agent_in(turn, &work.role).map_or("", AgentKind::name),
        };
        let used = jobs.iter().fold(Tokens::default(), |mut all, job| { all += job.job.seen.tokens; all });
        let took: Vec<i64> = jobs.iter().filter_map(|job| Some(job.ended.or((job.job.state == JobState::Runs).then(now_ms))? - job.started?)).collect();
        // How it went has the time and the tokens of what is over.
        let cost = if over || jobs.is_empty() { String::new() } else { columns((!took.is_empty()).then(|| super::crew_talk::span(took.iter().sum())), used) };
        let asked = view.cards.iter().any(|(_, role, _)| *role == work.role);
        let busy = match state {
            Some(JobState::Runs) if asked => Some("waits for your answer".to_owned()),
            Some(JobState::Runs) => job.map(|job| at_work(&view.doing(Some(job.job.id), now_ms()), work)),
            Some(JobState::Queued) => Some(match view.jobs.values().find(|job| job.job.state == JobState::Runs).filter(|other| other.job.role != work.role) {
                Some(other) => format!("waits for {}", view.def.title(&other.job.role)),
                None => word.clone(),
            }),
            Some(JobState::Waits) => Some(word.clone()),
            _ if leads => Some(at_work(&view.doing(None, now_ms()), work)),
            _ => None,
        }.map(|words| printable(&words).into_owned());
        let line = self.line(vec![Span::styled(format!("  {mark} "), style)], (&title, agent), self.widths(), &cost, busy.as_ref().map_or(12, |words| words.width().min(12)), |room| match &busy {
            Some(words) if runs && !asked => crew_motion::lit(&head_fit(words, room), self.step),
            Some(words) => vec![Span::styled(head_fit(words, room), if asked { warn() } else { dim() })],
            None => self.did(work, state.filter(|state| *state != JobState::Done).map(|_| word.as_str()), room),
        });
        self.rows.push(Row { line, item, live: runs, files: Vec::new() });
        let indent = if self.width >= WIDE { let (names, agents) = self.widths(); 8 + names + agents } else { 4 };
        let wide = self.width.min(COLUMNS);
        if runs && let Some(job) = job {
            let plan = view.plan(job.job.id, now_ms());
            if !plan.0.is_empty() { self.rows.push(Row { line: crew_progress::step(&plan, indent, wide), item, live: true, files: Vec::new() }); }
        }
        if !work.files.is_empty() { for (line, files) in names(&work.files, indent, wide) { self.rows.push(Row { line, item, live: runs, files }); } }
        self.subagents(&work.subagents, item);
    }

    /// Those that work, then the last ones, in the order they began.
    fn subagents(&mut self, all: &[Subagent], item: Option<Item>) {
        let mut shown: Vec<&Subagent> = all.iter().filter(|one| one.ended.is_none()).take(SUBAGENTS).collect();
        shown.extend(all.iter().rev().filter(|one| one.ended.is_some()).take(SUBAGENTS - shown.len()));
        shown.sort_by_key(|one| one.event);
        let wide = self.width.min(COLUMNS);
        for one in &shown {
            let (mark, style) = subagent_mark(one, self.step);
            let lead = [Span::styled("    └ ", dim()), Span::styled(format!("{mark} "), style)];
            let took = one.ended.unwrap_or_else(now_ms) - one.began;
            let cost = columns(Some(super::crew_talk::span(took)), one.tokens);
            let room = wide.saturating_sub(width_of(&lead));
            // Where both do not fit, what it does is worth more than what it cost.
            let cost = if room >= cost.width() + 24 { cost } else { String::new() };
            let room = room.saturating_sub(if cost.is_empty() { 0 } else { cost.width() + 2 });
            let words = printable(&subagent_words(one)).into_owned();
            let name = head_fit(&printable(&subagent_name(one)), room.saturating_sub(words.width() + 2).max(room / 2));
            let words = head_fit(&words, room.saturating_sub(name.width() + 2));
            let mut spans = Vec::from(lead);
            spans.push(Span::raw(format!("{name}  ")));
            if one.ended.is_none() { spans.extend(crew_motion::lit(&words, self.step)); } else { spans.push(Span::styled(words, dim())); }
            if !cost.is_empty() { spans.push(Span::styled(format!("{}{cost}", " ".repeat(wide.saturating_sub(width_of(&spans) + cost.width()))), dim())); }
            self.rows.push(Row { line: Line::from(spans), item, live: one.ended.is_none(), files: Vec::new() });
        }
        if all.len() > shown.len() {
            let more = plural(all.len() - shown.len(), "more subagent", "more subagents");
            self.rows.push(Row { line: Line::styled(format!("    └ {more}"), dim()), item, live: false, files: Vec::new() });
        }
    }

    /// Its files, how the tests ended and what became of the branches, in the room there is. `word`: how it stands if it is not done.
    fn did(&self, work: &Work, word: Option<&str>, room: usize) -> Vec<Span<'static>> {
        let mut spans: Vec<Span> = word.map(|word| Span::styled(word.to_owned(), warn())).into_iter().collect();
        let sep = |spans: &mut Vec<Span<'static>>| if !spans.is_empty() { spans.push(Span::styled(" · ", dim())); };
        if !work.files.is_empty() { sep(&mut spans); spans.extend(amount(&work.files)); }
        if !work.tests.is_empty() {
            let part = Part { job: None, at: 0, role: String::new(), agent: None, what: String::new(), files: Vec::new(), tests: work.tests.clone(), took: 0, tokens: Tokens::default() };
            let tests = crew_progress::did(&part, None, room.saturating_sub(width_of(&spans) + 3));
            sep(&mut spans);
            spans.extend(tests);
        }
        if !work.branches.is_empty() {
            let left = room.saturating_sub(width_of(&spans) + 3);
            if left > 8 { sep(&mut spans); spans.push(Span::styled(head_fit(&printable(&work.branches.join(", ")), left), dim())); }
        }
        if spans.is_empty() {
            let reads = self.view.def.roles.get(&work.role).is_some_and(|role| role.access == Access::Read);
            spans.push(Span::styled(if reads { "only read" } else { "done" }, dim()));
        }
        spans
    }

    /// Sets the answer apart from what stands above it.
    pub(super) fn answer_head(&mut self, title: &str, at: i64) {
        self.gap();
        self.add(None, [ruled_in(vec![Span::styled(format!(" {title}"), theme::key())], &time_of(at), self.width, theme::accent())]);
        self.add(None, [Line::default()]);
    }
}
