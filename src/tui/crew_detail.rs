//! Everything of a turn or a job, behind `enter`: progress texts, reports, commands.

use super::code::{self, Lang};
use super::{crew_motion, crew_progress, crew_talk};
use super::crew_talk::{Item, images, marked, points, role_name, ruled, span, status, strings, time, yours};
use super::markdown;
use super::theme::{self, accent, bold, dim, err, plain, warn};
use super::ui::{head_fit, plural};
use crate::cli::plain as printable;
use crate::crew::JobId;
use crate::crew::db::{Event, JobState, Kind, State, TaskState};
use crate::crew::def::{COORDINATOR, RoleDef};
use crate::crew::view::View;
use ratatui::text::{Line, Span};

/// Names the model and the effort of a role.
type Shown<'a> = &'a dyn Fn(&RoleDef) -> (String, String);

struct Page<'a> {
    view: &'a View,
    shown: Shown<'a>,
    width: usize,
    lines: Vec<Line<'static>>,
    /// Whose words the last lines are.
    speaker: Option<String>,
    /// What the last lines are: something else stands apart from them.
    last: Option<Kind>,
}

pub(super) fn lines(view: &View, item: Item, width: usize, shown: Shown) -> Vec<Line<'static>> {
    let mut page = Page { view, shown, width, lines: Vec::new(), speaker: None, last: None };
    match item {
        Item::Turn(at) => {
            let Some(turn) = view.turns.get(at) else { return Vec::new() };
            for message in &turn.messages {
                page.lines.extend(yours(&message.text, theme::chat_text(), width, usize::MAX));
                page.lines.extend(images(&message.images, width).into_iter().map(|(line, _)| line));
            }
            for event in &turn.events { page.event(event); }
            if at == view.now {
                let jobs: Vec<JobId> = turn.jobs.iter().copied().filter(|id| view.jobs.get(id).is_some_and(|job| job.job.state == JobState::Runs)).collect();
                if jobs.is_empty() { page.now(None); }
                for id in jobs { page.now(Some(id)); }
            }
        }
        // It has no page of its own.
        Item::Went(_) => {}
        Item::Message(id) => {
            let Some(message) = view.turns.iter().flat_map(|turn| &turn.messages).find(|message| message.id == id) else { return Vec::new() };
            page.lines.extend(yours(&message.text, theme::chat_text(), width, usize::MAX));
            page.lines.extend(images(&message.images, width).into_iter().map(|(line, _)| line));
        }
        Item::Own(at) => {
            page.head(COORDINATOR, None);
            for event in view.turns.get(at).iter().flat_map(|turn| &turn.events).filter(|event| own(event)) { page.event(event); }
        }
        Item::Open(0) => page.coordinator(),
        Item::Job(id) | Item::Open(id) => page.job(id),
        Item::Task(at) => page.task(at),
    }
    page.lines
}

impl Page<'_> {
    fn text(&mut self, mark: &str, text: &str, style: ratatui::style::Style) {
        self.lines.extend(marked(mark, text, style, self.width, usize::MAX));
    }

    /// An empty row before something else, once.
    fn gap(&mut self) { if self.lines.last().is_some_and(|line| !line.spans.is_empty()) { self.lines.push(Line::default()); } }

    fn command(&mut self, text: &str) { self.lines.extend(code::rows(&crate::cli::exact(text), Lang::Shell, "  $ ", self.width)); }

    /// What is done at this moment, below all that was.
    fn now(&mut self, job: Option<JobId>) {
        if self.view.state != State::Works { return; }
        let words = crew_talk::now(&self.view.doing(job, crate::model::now_ms()));
        let name = job.and_then(|id| self.view.jobs.get(&id)).map_or(COORDINATOR, |job| job.job.role.as_str());
        self.gap();
        let words = head_fit(&printable(&format!("{}  {words}", role_name(name))), self.width.saturating_sub(4));
        self.lines.push(crew_motion::now(&words));
    }

    fn markdown(&mut self, text: &str) { self.lines.extend(markdown::render(&printable(text), "  ", self.width, plain())); }

    /// A role with its agent as the crew has it now.
    fn head(&mut self, name: &str, actual: Option<crate::model::AgentKind>) {
        let mut head = vec![Span::styled(role_name(name), bold())];
        let role = self.view.def.roles.get(name);
        if let Some(agent) = actual.or_else(|| role.map(|role| role.agent)) {
            head.push(Span::styled(format!(" · {}", agent.name()), theme::agent(agent)));
        }
        if let Some(role) = role.filter(|role| actual.is_none_or(|agent| agent == role.agent)) {
            let (model, effort) = (self.shown)(role);
            let set = [model, effort].into_iter().filter(|text| text != "default");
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

    /// What the Coordinator left open, with the commands it ran and what was refused.
    fn coordinator(&mut self) {
        self.head(COORDINATOR, None);
        self.open(0);
        let failed = |event: &&Event| own(event) && matches!(event.kind, Kind::Command | Kind::Refused);
        for event in self.view.turns.iter().flat_map(|turn| &turn.events).filter(failed) { self.event(event); }
    }

    fn job(&mut self, id: JobId) {
        let Some(job) = self.view.jobs.get(&id) else { return };
        let (mark, word, style) = status(job);
        self.head(&job.job.role, job.agent);
        let mark = if job.job.state == JobState::Runs { crew_motion::mark(crew_motion::step()) } else { mark };
        let elapsed = time(job).map_or_else(String::new, |time| format!(" · {time}"));
        self.lines.push(Line::from(vec![Span::styled(format!("{mark} {word}"), style), Span::styled(elapsed, dim())]));
        let used = job.job.seen.tokens;
        let count = |n: u64, what: &str| (n > 0).then(|| format!("{} {what}", theme::token_amount(n as i64)));
        let tokens = [count(used.new, "new input"), count(used.cached, "cached input"), count(used.out, "output")];
        // The session of the role, so only while it works on this.
        let own = job.job.state == JobState::Runs && self.view.def.roles.get(&job.job.role).is_some_and(|role| job.agent.is_none_or(|agent| agent == role.agent));
        let context = self.view.contexts.get(&job.job.role).filter(|_| own).and_then(crew_progress::filled).map(|text| format!("context {text}"));
        let tokens = tokens.into_iter().flatten().chain(context).collect::<Vec<_>>().join(" · ");
        if !tokens.is_empty() { self.text("  ", &tokens, dim()); }
        self.open(id);
        let steps = crew_progress::steps(&self.view.plan(id, crate::model::now_ms()), job.job.state == JobState::Runs, self.width);
        if !steps.is_empty() { self.gap(); }
        self.lines.extend(steps);
        for event in self.view.turns.iter().flat_map(|turn| &turn.events).filter(|event| event.job == Some(id)) { self.event(event); }
        if job.job.state == JobState::Runs { self.now(Some(id)); }
    }

    fn task(&mut self, at: usize) {
        let Some(task) = self.view.tasks.get(at) else { return };
        self.head(&task.role, None);
        self.gap();
        self.command(&task.line);
        self.gap();
        let state = if task.may_run { "may still run: frag could not stop it" } else { task.state.as_str() };
        let state = format!("{state} · {}", span(task.ended.unwrap_or_else(crate::model::now_ms) - task.started));
        if task.state == TaskState::Works && !task.may_run { self.lines.push(crew_motion::now(&state)); } else { self.text("  ", &state, dim()); }
        self.lines.push(Line::default());
        if task.tail.trim().is_empty() { self.text("  ", "No output yet.", dim()); } else { self.text("  ", &task.tail, plain()); }
    }

    /// A head where another role goes on.
    fn speaks(&mut self, event: &Event, role: &str) {
        if self.speaker.as_deref() == Some(role) { return; }
        self.speaker = Some(role.to_owned());
        // A job is an event of the Coordinator's too, but not its agent's.
        let agent = event.job.filter(|_| role != COORDINATOR).and_then(|id| self.view.jobs.get(&id)).and_then(|job| job.agent)
            .or_else(|| self.view.def.roles.get(role).map(|role| role.agent));
        let mut head = vec![Span::styled(if role == "frag" { role.to_owned() } else { role_name(role) }, bold())];
        head.extend(agent.map(|agent| Span::styled(format!(" · {}", agent.name()), theme::agent(agent))));
        let at = theme::head_time(event.at, &mut Some(chrono::Local::now().date_naive()), crate::model::now_ms());
        self.lines.extend([Line::default(), ruled(head, &at, self.width)]);
        self.last = None;
    }

    fn event(&mut self, event: &Event) {
        if matches!(event.kind, Kind::User | Kind::NotSent | Kind::Turn | Kind::TurnEnd | Kind::Plan | Kind::Tool | Kind::ToolEnd | Kind::File | Kind::Subagent) { return; }
        // A job is given by the Coordinator; its event names who gets it.
        let role = event.role.as_deref().unwrap_or("frag");
        self.speaks(event, if event.kind == Kind::Job { COORDINATOR } else { role });
        // Short commands stand together; all else, and code of several lines, stands apart.
        let short = |kind| kind == Kind::Command && !event.text.trim_end().contains('\n');
        if self.last.is_some_and(|last| last != event.kind || !short(last)) && event.kind != Kind::Settled { self.gap(); }
        self.last = Some(if event.kind == Kind::Command && !short(event.kind) { Kind::Said } else { event.kind });
        match event.kind {
            Kind::Said | Kind::Answer => self.markdown(&event.text),
            Kind::Question => {
                self.text("  ? ", &event.text, bold());
                for option in strings(event, "options") { self.text("  · ", option, plain()); }
            }
            Kind::Job => {
                let what = if event.text.is_empty() { "check the changes" } else { &event.text };
                self.text("  → ", &format!("{}: {what}", role_name(role)), accent());
            }
            Kind::Result => self.report(event),
            Kind::Command => {
                let exit = event.payload["exit"].as_i64().unwrap_or(0);
                self.command(&event.text);
                if exit != 0 { self.text("    ", &format!("exit {exit}"), warn()); }
            }
            Kind::Changes => {
                let files = event.payload["files"].as_array().into_iter().flatten().filter(|file| file["named"] == true).count();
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
            }
            Kind::Refused => self.text("  ✗ ", &format!("refused: {}", event.text), warn()),
            Kind::Error => self.text("  ✗ ", &event.text, err()),
            Kind::Notice | Kind::Undo => self.text("  ", &event.text, dim()),
            Kind::User | Kind::NotSent | Kind::Turn | Kind::TurnEnd | Kind::Plan | Kind::Tool | Kind::ToolEnd | Kind::File | Kind::Subagent => {}
        }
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

/// Whether an event is of the Coordinator's own work.
fn own(event: &Event) -> bool { event.job.is_none() && event.role.as_deref() == Some(COORDINATOR) }

/// How long ago and by whom, for the head of a diff.
pub(super) fn made(role: &str, at: i64) -> String { format!("{} · {} ago", role_name(role), span(crate::model::now_ms() - at)) }
