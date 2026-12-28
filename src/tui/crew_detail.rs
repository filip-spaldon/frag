//! Everything of a turn or a job, behind `enter`: progress texts, thinking, reports, commands, in the
//! order they came. What is done now is apart from them: the window keeps it in sight.

use super::code::{self, Lang};
use super::{crew_motion, crew_progress, crew_talk, crew_work};
use super::crew_talk::{Item, images, marked, points, ruled, span, status, strings, time, time_of, yours};
use super::markdown;
use super::theme::{self, accent, bold, dim, err, plain, warn};
use super::ui::{head_fit, plural};
use crate::cli::plain as printable;
use crate::crew::{JobId, Tokens};
use crate::crew::db::{Event, JobState, Kind, TaskState};
use crate::crew::def::{COORDINATOR, RoleDef};
use crate::crew::subagents::Subagent;
use crate::crew::view::{Turn, View};
use ratatui::text::{Line, Span};
use std::collections::{BTreeMap, BTreeSet};
use unicode_width::UnicodeWidthStr;

/// Rows of a thought that is shown whole. A longer one folds to its first rows.
const THOUGHT: usize = 4;
const FOLDED: usize = 2;

/// Names the model and the effort of a role.
type Shown<'a> = &'a dyn Fn(&RoleDef) -> (String, String);

struct Page<'a> {
    view: &'a View,
    word: &'static str,
    alive: bool,
    shown: Shown<'a>,
    width: usize,
    lines: Vec<Line<'static>>,
    /// Whose words the last lines are.
    speaker: Option<String>,
    /// What the last lines are: something else stands apart from them.
    last: Option<Kind>,
    /// The long thoughts the user has unfolded, and the lines that fold one or unfold it, by its event.
    unfolded: &'a BTreeSet<i64>,
    folds: BTreeMap<usize, i64>,
    now: Vec<Line<'static>>,
    subagents: Vec<Subagent>,
    /// The turn of the conversation it is about.
    turn: Option<&'a Turn>,
}

#[derive(Default)]
pub(super) struct Details {
    pub lines: Vec<Line<'static>>,
    /// The lines that fold a long thought or unfold it, by its event.
    pub folds: BTreeMap<usize, i64>,
    /// What is done at this moment, a line for each that works.
    pub now: Vec<Line<'static>>,
}

/// Whether more comes at the end of the details of an item.
pub(super) fn grows(view: &View, item: Item) -> bool {
    match item {
        Item::Turn(at) => at == view.now && view.turns.get(at).is_some_and(|turn| !view.is_over(at, turn)),
        Item::Job(id) => view.jobs.get(&id).is_some_and(|job| matches!(job.job.state, JobState::Queued | JobState::Runs | JobState::Waits)),
        Item::Task(at) => view.tasks.get(at).is_some_and(|task| task.state == TaskState::Works),
        _ => false,
    }
}

/// `word`, `alive`: what the crew does, and whether its process runs.
pub(super) fn details(view: &View, item: Item, (word, alive): (&'static str, bool), width: usize, unfolded: &BTreeSet<i64>, shown: Shown) -> Details {
    let mut page = Page { view, word, alive, shown, width, lines: Vec::new(), speaker: None, last: None, unfolded, folds: BTreeMap::new(), now: Vec::new(), subagents: Vec::new(), turn: None };
    page.turn = match item {
        Item::Turn(at) | Item::Own(at) => view.turns.get(at),
        Item::Job(id) => view.turns.iter().find(|turn| turn.jobs.contains(&id)),
        _ => None,
    };
    match item {
        Item::Turn(at) => {
            let Some(turn) = view.turns.get(at) else { return Default::default() };
            for message in &turn.messages {
                page.gap();
                page.lines.extend(yours(&message.text, theme::chat_text(), width, usize::MAX, &time_of(message.at)));
                page.lines.extend(images(&message.images, width).into_iter().map(|(line, _)| line));
            }
            page.events(turn.events.iter());
            if view.is_over(at, turn) { page.used(turn); }
            if at == view.now {
                let jobs: Vec<JobId> = turn.jobs.iter().copied().filter(|id| view.jobs.get(id).is_some_and(|job| job.job.state == JobState::Runs)).collect();
                if jobs.is_empty() { page.now(None); }
                for id in jobs { page.now(Some(id)); }
            }
        }
        // They have no page of their own.
        Item::Went(_) | Item::Notes(_) => {}
        Item::Message(id) => {
            let Some(message) = view.turns.iter().flat_map(|turn| &turn.messages).find(|message| message.id == id) else { return Default::default() };
            page.lines.extend(yours(&message.text, theme::chat_text(), width, usize::MAX, &time_of(message.at)));
            page.lines.extend(images(&message.images, width).into_iter().map(|(line, _)| line));
        }
        Item::Own(at) => {
            page.head(COORDINATOR, None);
            if let Some(turn) = view.turns.get(at) {
                let (took, tokens) = View::own_use(turn);
                let words = (took >= 1000).then(|| span(took)).into_iter().chain(counts(tokens)).collect::<Vec<_>>().join(" · ");
                if !words.is_empty() { page.text("  ", &words, dim()); }
            }
            page.events(view.turns.get(at).iter().flat_map(|turn| &turn.events).filter(|event| own(event)));
        }
        // It unfolds in the conversation.
        Item::Open(_) => {}
        Item::Next(id) => page.lines = super::crew_next::whole(view, id, width),
        Item::Job(id) => page.job(id),
        Item::Task(at) => page.task(at),
    }
    if grows(view, item) && !matches!(item, Item::Task(_)) { page.held(); }
    Details { lines: page.lines, folds: page.folds, now: page.now }
}

impl Page<'_> {
    fn text(&mut self, mark: &str, text: &str, style: ratatui::style::Style) {
        self.lines.extend(marked(mark, text, style, self.width, usize::MAX));
    }

    /// Why something was refused, whole.
    fn why(&mut self, event: &Event) {
        if let Some(why) = crate::crew::report::why_refused(&event.payload) { self.text("    ", &format!("because: {why}"), dim()); }
    }

    /// An empty row before something else, once.
    fn gap(&mut self) { if self.lines.last().is_some_and(|line| !line.spans.is_empty()) { self.lines.push(Line::default()); } }

    fn command(&mut self, text: &str) { self.lines.extend(code::rows(&crate::cli::exact(text), Lang::Shell, "  $ ", self.width)); }

    /// What is done at this moment.
    fn now(&mut self, job: Option<JobId>) {
        // While one waits for an answer another role can go on.
        if !(self.word == "works" || self.word == "needs you" && job.is_some()) { return; }
        let words = crew_talk::now(&self.view.doing(job, crate::model::now_ms()));
        let name = job.and_then(|id| self.view.jobs.get(&id)).map_or(COORDINATOR, |job| job.job.role.as_str());
        let words = head_fit(&printable(&format!("{}  {words}", self.view.def.title(name))), self.width.saturating_sub(4));
        self.now.push(crew_motion::now(&words));
    }

    /// Why the crew does not go on, in the words of the conversation.
    fn held(&mut self) {
        let text = match self.word {
            "needs you" if !self.view.cards.is_empty() => "◌ waits for your answer",
            "waits" => "◌ waits for a quota",
            "paused" => "■ paused",
            "stopped" => &format!("■ stopped: the {}'s process has ended", self.view.def.whole()),
            _ => return,
        };
        self.now.push(Line::styled(format!("  {}", head_fit(text, self.width.saturating_sub(2))), accent()));
    }

    fn markdown(&mut self, text: &str) { self.lines.extend(markdown::render(&printable(text), "  ", self.width, plain())); }

    /// A role with its agent as the crew has it now.
    fn head(&mut self, name: &str, actual: Option<crate::model::AgentKind>) {
        let actual = actual.or_else(|| self.view.agent_in(self.turn, name));
        let title = self.view.title_in(self.turn, name);
        let role = self.view.def.roles.get(name);
        let agent = actual.filter(|agent| agent.name() != title).map(|agent| Span::styled(format!(" · {}", agent.name()), theme::agent(agent)));
        let mut head = vec![Span::styled(title, bold())];
        head.extend(agent);
        if let Some(role) = role.filter(|role| actual.is_none_or(|agent| agent == role.agent)) {
            let (model, effort) = (self.shown)(role);
            let set = [model, effort].into_iter().filter(|text| !["default", "…", "unknown", "unavailable"].contains(&text.as_str()));
            head.extend(set.map(|text| Span::styled(format!(" · {text}"), dim())));
        }
        self.lines.push(Line::from(head));
    }

    fn open(&mut self, id: JobId) {
        let Some((_, items)) = self.view.open.iter().find(|(job, _)| *job == id) else { return };
        let role = self.view.jobs.get(&id).map_or(COORDINATOR, |job| job.job.role.as_str());
        self.lines.extend([Line::default(), Line::styled("! Not finished", warn().patch(bold()))]);
        for text in points(items, role) { self.text("  - ", text, plain()); }
    }

    fn job(&mut self, id: JobId) {
        let Some(job) = self.view.jobs.get(&id) else { return };
        let (mark, word, style) = status(job);
        self.head(&job.job.role, job.agent);
        let mark = if job.job.state == JobState::Runs { crew_motion::mark(crew_motion::step()) } else { mark };
        let elapsed = time(job).map_or_else(String::new, |time| format!(" · {time}"));
        self.lines.push(Line::from(vec![Span::styled(format!("{mark} {word}"), style), Span::styled(elapsed, dim())]));
        // The session of the role, so only while it works on this.
        let own = job.job.state == JobState::Runs && self.view.def.roles.get(&job.job.role).is_some_and(|role| job.agent.is_none_or(|agent| agent == role.agent));
        let context = self.view.contexts.get(&job.job.role).filter(|_| own).and_then(crew_progress::filled).map(|text| format!("context {text}"));
        let tokens = counts(job.job.seen.tokens).chain(context).collect::<Vec<_>>().join(" · ");
        if !tokens.is_empty() { self.text("  ", &tokens, dim()); }
        self.open(id);
        let steps = crew_progress::steps(&self.view.plan(id, crate::model::now_ms()), job.job.state == JobState::Runs, self.width);
        if !steps.is_empty() { self.gap(); }
        self.lines.extend(steps);
        self.events(self.view.turns.iter().flat_map(|turn| &turn.events).filter(|event| event.job == Some(id)));
        if job.job.state == JobState::Runs { self.now(Some(id)); }
    }

    /// What each role used for a turn, below all of it.
    fn used(&mut self, turn: &Turn) {
        let used = self.view.used(turn);
        if used.is_empty() { return; }
        let all = used.iter().map(|(_, tokens)| tokens.new + tokens.out).sum::<u64>();
        self.gap();
        self.lines.push(ruled(vec![Span::styled("Tokens", bold())], &theme::token_amount(all as i64), self.width));
        let widest = used.iter().map(|(role, _)| self.view.title_in(Some(turn), role).width()).max().unwrap_or(0);
        for (role, tokens) in used {
            let (name, words) = (self.view.title_in(Some(turn), role), counts(tokens).collect::<Vec<_>>().join(" · "));
            self.text(&format!("  {name}{}  ", " ".repeat(widest - name.width())), &words, dim());
        }
    }

    fn task(&mut self, at: usize) {
        let Some(task) = self.view.tasks.get(at) else { return };
        self.head(&task.role, None);
        self.gap();
        self.command(&task.line);
        self.gap();
        let state = if task.may_run { "may still run: frag could not stop it" } else { task.state.as_str() };
        let state = format!("{state} · {}", span(task.ended.unwrap_or_else(crate::model::now_ms) - task.started));
        if task.state == TaskState::Works && !task.may_run && self.alive { self.now.push(crew_motion::now(&state)); } else {
            self.text("  ", &state, dim());
            self.gap();
        }
        if task.tail.trim().is_empty() { self.text("  ", "No output yet.", dim()); } else { self.text("  ", &task.tail, plain()); }
    }

    /// A head where another role goes on.
    fn speaks(&mut self, event: &Event, role: &str) {
        // A job is an event of the Coordinator's too, but not its agent's.
        let agent = event.job.filter(|_| role != COORDINATOR).and_then(|id| self.view.jobs.get(&id)).and_then(|job| job.agent)
            .or_else(|| self.view.agent_at(self.turn, event));
        let title = if role == "frag" { role.to_owned() } else if event.role.as_deref() == Some(role) { self.view.title_at(self.turn, event) } else { self.view.title_in(self.turn, role) };
        // In Solo another agent can go on in the same place.
        let speaker = format!("{role} {title}");
        if self.speaker.as_ref() == Some(&speaker) { return; }
        self.speaker = Some(speaker);
        let agent = agent.filter(|agent| agent.name() != title);
        let mut head = vec![Span::styled(title, bold())];
        head.extend(agent.map(|agent| Span::styled(format!(" · {}", agent.name()), theme::agent(agent))));
        let at = theme::head_time(event.at, &mut Some(chrono::Local::now().date_naive()), crate::model::now_ms());
        self.gap();
        self.lines.push(ruled(head, &at, self.width));
        self.last = None;
    }

    /// The events as they came. The answer to a question of frag stays below it.
    fn events<'e>(&mut self, events: impl Iterator<Item = &'e Event>) {
        let mut steps: Vec<Vec<&Event>> = Vec::new();
        let events: Vec<&Event> = events.collect();
        // Each role names its own.
        let roles: BTreeSet<&str> = events.iter().filter(|event| event.kind == Kind::Subagent).filter_map(|event| event.role.as_deref()).collect();
        self.subagents = roles.into_iter().flat_map(|role| self.view.subagents(events.iter().copied().filter(move |event| event.role.as_deref() == Some(role)), crate::model::now_ms())).collect();
        for event in events {
            if matches!(event.kind, Kind::User | Kind::NotSent | Kind::Turn | Kind::TurnEnd | Kind::Plan | Kind::Tool | Kind::ToolEnd | Kind::File)
                || event.kind == Kind::Subagent && !self.subagents.iter().any(|one| one.event == event.id) { continue; }
            let asked = |step: &&mut Vec<&Event>| step[0].kind == Kind::Card && step[0].payload["card"] == event.payload["card"];
            match steps.iter_mut().rev().find(asked).filter(|_| event.kind == Kind::Settled) {
                Some(step) => step.push(event),
                None => steps.push(vec![event]),
            }
        }
        for event in steps.into_iter().flatten() { self.event(event); }
    }

    /// What a role thought, quieter than what it said. A long one folds.
    fn thinking(&mut self, event: &Event) {
        let text = markdown::render(&printable(&event.text), "    ", self.width, dim());
        let (long, open) = (text.len() > THOUGHT, self.unfolded.contains(&event.id));
        let mark = if !long { "  " } else if open { "  ▾ " } else { "  ▸ " };
        let rows = if long && !open { format!(" · {}", plural(text.len(), "line", "lines")) } else { String::new() };
        let start = self.lines.len();
        self.lines.push(Line::from(vec![Span::styled(mark, accent()), Span::styled(format!("Thinking{rows}"), dim())]));
        self.lines.extend(text.into_iter().take(if long && !open { FOLDED } else { usize::MAX }));
        // Unfolded only its head folds it, so that its text can be marked.
        if long { self.folds.extend((start..if open { start + 1 } else { self.lines.len() }).map(|at| (at, event.id))); }
    }

    fn event(&mut self, event: &Event) {
        // A job is given by the Coordinator; its event names who gets it.
        let role = event.role.as_deref().unwrap_or("frag");
        self.speaks(event, if event.kind == Kind::Job { COORDINATOR } else { role });
        // Short commands stand together; all else, and code of several lines, stands apart.
        let short = |kind| kind == Kind::Subagent || kind == Kind::Command && !event.text.trim_end().contains('\n');
        if self.last.is_some_and(|last| last != event.kind || !short(last)) && !(event.kind == Kind::Settled && self.last == Some(Kind::Card)) { self.gap(); }
        self.last = Some(if event.kind == Kind::Command && !short(event.kind) { Kind::Said } else { event.kind });
        match event.kind {
            Kind::Said | Kind::Answer => self.markdown(&event.text),
            Kind::Thinking => self.thinking(event),
            Kind::Question => {
                self.text("  ? ", &event.text, bold());
                for option in strings(event, "options") { self.text("  · ", option, plain()); }
            }
            Kind::Job => {
                let what = if event.text.is_empty() { "check the changes" } else { &event.text };
                self.text("  → ", &format!("{}: {what}", self.view.def.title(role)), accent());
            }
            Kind::Result => self.report(event),
            Kind::Command => {
                let exit = event.payload["exit"].as_i64().unwrap_or(0);
                self.command(&event.text);
                if exit != 0 { self.text("    ", &format!("exit {exit}"), warn()); }
            }
            Kind::Changes => {
                let files = event.payload["files"].as_array().into_iter().flatten().filter(|file| file["named"] != false).count();
                self.text("  ", &format!("changed {} · c shows them", plural(files, "file", "files")), dim());
            }
            Kind::Card => {
                // The command stands whole below, where it ran or was refused.
                let mut rest = event.text.trim_end().lines();
                let first = rest.next().unwrap_or("");
                let more = rest.count();
                self.text("  ! ", &format!("asks: {first}"), warn());
                if more > 0 { self.text("    ", &format!("… {} more", plural(more, "line", "lines")), dim()); }
            }
            Kind::Settled => self.text("    ", &event.text, dim()),
            Kind::Refused if event.text.trim_end().contains('\n') => {
                self.text("  ✗ ", "refused:", warn());
                self.command(&event.text);
                self.why(event);
            }
            Kind::Refused => {
                self.text("  ✗ ", &format!("refused: {}", event.text), warn());
                self.why(event);
            }
            Kind::Error => self.text("  ✗ ", &event.text, err()),
            Kind::Notice | Kind::Undo => self.text("  ", &event.text, dim()),
            Kind::Subagent => self.subagent(event.id),
            Kind::User | Kind::NotSent | Kind::Turn | Kind::TurnEnd | Kind::Plan | Kind::Tool | Kind::ToolEnd | Kind::File => {}
        }
    }

    /// Where it began stands how it is with it now.
    fn subagent(&mut self, event: i64) {
        let Some(one) = self.subagents.iter().find(|one| one.event == event) else { return };
        let (mark, style) = crew_work::subagent_mark(one, crew_motion::step());
        let took = span(one.ended.unwrap_or_else(crate::model::now_ms) - one.began);
        let tokens = (one.tokens.new + one.tokens.out > 0).then(|| format!("{} tokens", theme::token_amount((one.tokens.new + one.tokens.out) as i64)));
        let words = [crew_work::subagent_words(one), took].into_iter().chain(tokens).collect::<Vec<_>>().join(" · ");
        let text = format!("subagent {}: {words}", crew_work::subagent_name(one));
        let style = if one.ok == Some(true) { dim() } else { style };
        self.lines.extend(marked(&format!("  {mark} "), &printable(&text), style, self.width, usize::MAX));
    }

    /// The role's own word on its job, which can differ from what frag shows.
    fn report(&mut self, event: &Event) {
        let report = event.job.and_then(|job| self.view.jobs.get(&job)?.job.report.as_ref());
        let word = report.and_then(|report| Some(serde_json::to_value(report.status).ok()?.as_str()?.to_owned()));
        self.text("  ", &format!("Reports {}:", word.as_deref().unwrap_or("its work")), bold());
        self.markdown(&event.text);
        let Some(report) = report else { return };
        if !(report.why.trim().is_empty() && report.not_done.is_empty() && report.checks.is_empty()) { self.gap(); }
        if !report.why.trim().is_empty() { self.text("  why: ", &report.why, plain()); }
        for item in &report.not_done { self.text("  not done: ", item, plain()); }
        for check in &report.checks { self.text("  checked: ", check, plain()); }
    }
}

/// Tokens in words, each kind there is.
fn counts(used: Tokens) -> impl Iterator<Item = String> {
    let count = |n: u64, what: &str| (n > 0).then(|| format!("{} {what}", theme::token_amount(n as i64)));
    [count(used.new, "new input"), count(used.cached, "cached input"), count(used.out, "output")].into_iter().flatten()
}

/// Whether an event is of the Coordinator's own work.
fn own(event: &Event) -> bool { event.job.is_none() && event.role.as_deref() == Some(COORDINATOR) }

/// How long ago and by whom, for the head of a diff.
pub(super) fn made(who: &str, at: i64) -> String { format!("{who} · {} ago", span(crate::model::now_ms() - at)) }
