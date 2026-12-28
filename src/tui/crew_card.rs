//! What frag asks the user in the crew window: who wants what, and why it is asked.

use super::code::{self, Lang};
use super::theme::{self, bold, dim, plain, warn};
use super::ui::wrap_line;
use crate::cli::exact;
use crate::crew::db::{Card, Command, Decision, Scope};
use crate::crew::def::CrewDef;
use crate::crew::policy::{Class, OwnedKind, classify};
use ratatui::text::{Line, Span};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A key this soon after a card appeared was meant for something else.
const TOO_SOON: Duration = Duration::from_millis(300);

/// The card the user sees, and since when.
#[derive(Default)]
pub(super) struct Seen {
    card: Option<(i64, Instant)>,
    /// The class of the last card. To judge it takes milliseconds, and the window is drawn ten times a second.
    class: Cell<Option<(i64, Class)>>,
}

impl Seen {
    /// Notes the card that is drawn now.
    pub fn shows(&mut self, card: Option<i64>) {
        if self.card.map(|(id, _)| id) != card { self.card = card.map(|id| (id, Instant::now())); }
    }

    pub fn id(&self) -> Option<i64> { self.card.map(|(id, _)| id) }

    /// What a card asks about. `project`, and what counts as outside also in it.
    pub fn class(&self, id: i64, card: &Card, (project, closed): (&Path, &[PathBuf])) -> Class {
        if let Some((known, class)) = self.class.get() && known == id { return class; }
        let class = if let Card::Permission { request, .. } = card { classify(&request.as_request(project, closed)) } else { Class::Read };
        self.class.set(Some((id, class)));
        class
    }

    /// Whether the user could read the card when the key came, at `pressed`.
    pub fn ready(&self, id: i64, pressed: Instant) -> bool { self.card.is_some_and(|(shown, since)| shown == id && pressed.saturating_duration_since(since) >= TOO_SOON) }
}

pub(super) enum Answer {
    Send(Command),
    /// The line takes the reason.
    AskWhy,
}

/// What a key says to a card. None: it is text.
pub(super) fn answer(seen: &Seen, id: i64, card: &Card, c: char, pressed: Instant) -> Option<Answer> {
    if !seen.ready(id, pressed) { return None; }
    let allow = |scope| Some(Answer::Send(Command::Decide { request: id, decision: Decision::Allow, scope }));
    let choose = |decision| Some(Answer::Send(Command::Decide { request: id, decision, scope: Scope::Once }));
    match (c, card) {
        ('1', Card::QuotaWarning { alternative, .. }) => alternative.and_then(|_| choose(Decision::UseAlternative)),
        ('2', Card::QuotaWarning { .. }) => allow(Scope::Once),
        ('3', Card::QuotaWarning { reset, .. }) => reset.and_then(|_| choose(Decision::WaitForQuota)),
        ('1', _) => allow(Scope::Once),
        ('2', Card::Permission { lasting: true, .. }) => allow(Scope::Crew),
        ('3', Card::Permission { .. }) => Some(Answer::AskWhy),
        ('3', _) => Some(Answer::Send(refusal(id, String::new()))),
        _ => None,
    }
}

pub(super) fn refusal(id: i64, reason: String) -> Command {
    Command::Decide { request: id, decision: Decision::Deny { reason }, scope: Scope::Once }
}

/// The keys of a card with what they do.
pub(super) fn keys(def: &CrewDef, card: &Card) -> Vec<(&'static str, String)> {
    let keys: &[(&str, &str)] = match card {
        Card::QuotaWarning { alternative, reset, .. } => {
            let other = alternative.map(|agent| ("1", format!("use {} once", agent.name())));
            return other.into_iter().chain([("2", "go on".into())]).chain(reset.map(|_| ("3", "wait".into()))).collect();
        }
        Card::Permission { lasting: true, .. } => &[("1", "once"), ("2", if def.solo { "until the session ends" } else { "until the crew ends" }), ("3", "no, say why")],
        Card::Permission { .. } => &[("1", "once"), ("3", "no, say why")],
        Card::Rounds | Card::Goal { .. } => &[("1", "go on"), ("3", "stop")],
        Card::Quota { .. } => &[("1", "try now"), ("3", "give up")],
    };
    keys.iter().map(|(key, text)| (*key, (*text).into())).collect()
}

/// Who asks, what exactly, and why: the head and the text below it.
fn text(def: &CrewDef, class: Class, role: &str, card: &Card) -> (String, Vec<String>, Option<String>) {
    let who = def.speaker(role);
    let (what, request, lasting) = match card {
        Card::Rounds if def.solo => return ("Another agent has helped three rounds for this message. Go on?".into(), Vec::new(), None),
        Card::Rounds => return ("The crew has done three rounds of jobs for this message. Go on?".into(), Vec::new(), None),
        Card::Goal { rounds, tokens } => {
            return (format!("The goal is not met after {rounds} rounds and {} tokens. Go on?", crate::crew::amount(*tokens)), Vec::new(), None);
        }
        Card::QuotaWarning { agent, label, percent, reset, .. } => {
            let reset = reset.map_or_else(|| "Reset time unknown.".into(), |at| format!("Resets at {}.", crate::model::local_time(at)));
            return (format!("{} · {label} is {:.1}% used. {reset}",
                def.speaker_with(role, *agent), percent * 100.0), Vec::new(), None);
        }
        Card::Quota { until, agent, .. } => {
            // One job can have another agent than its role.
            let who = agent.map_or(who, |agent| def.speaker_with(role, agent));
            let until = until.map_or_else(|| "frag does not know until when.".into(), |until| format!("frag goes on at {}.", crate::model::local_time(until)));
            return (format!("The quota of {who} is used up. {until}"), Vec::new(), None);
        }
        Card::Permission { what, request, lasting, .. } => (what, request, *lasting),
    };
    let command = matches!(request.kind, OwnedKind::Command(_));
    let place = match class {
        Class::Protected if command => " that touches a protected place, an account or the system",
        Class::Protected => " in a protected place",
        // Any other command that can never be allowed for longer would run without the agent's sandbox.
        _ if command && !lasting => " outside the agent's sandbox",
        Class::Outside | Class::ReadOutside => " outside the project",
        Class::Look => " that looks at this computer",
        Class::Sensitive => " that publishes, deletes or runs an agent",
        Class::Unclear if command => " frag cannot judge",
        Class::EditInside | Class::CommandInside | Class::Local => " in the project",
        _ => "",
    };
    let (wants, text) = match &request.kind {
        OwnedKind::Command(line) => (format!("run a command{place}"), vec![line.clone()]),
        OwnedKind::Edit(paths) => (format!("change files{place}"), paths.iter().map(|path| path.display().to_string()).collect()),
        OwnedKind::Read(path) => (format!("read{place}"), vec![path.display().to_string()]),
        OwnedKind::Tool { server, name } => ("use a tool".into(), vec![format!("{name} of {server}")]),
        OwnedKind::Network(target) => ("connect to the network".into(), vec![target.clone()]),
        OwnedKind::Delegate => ("start a subagent".into(), Vec::new()),
        OwnedKind::Skill(name) => ("load a skill".into(), vec![name.clone()]),
        OwnedKind::Unknown => ("do something frag does not know".into(), vec![what.clone()]),
    };
    let end = if text.is_empty() { "" } else { ":" };
    (format!("{who} wants to {wants}{end}"), text, request.agent_note.clone().filter(|note| !note.trim().is_empty()))
}

/// Rows of the command or of the reason in the conversation.
const SHORT: usize = 2;

/// The card in at most `height` rows: who wants what, what that does in plain words, the start of the command, and the keys, which always show. A cut
/// text says so. Without a limit it is whole.
pub(super) fn lines(def: &CrewDef, class: Class, role: &str, card: &Card, width: usize, height: usize) -> Vec<Line<'static>> {
    let (head, what, note) = text(def, class, role, card);
    let row = |mark: &'static str, text: &str, style| {
        let wrapped = wrap_line(&Line::styled(exact(text).replace('\t', "    "), style), width.saturating_sub(3));
        wrapped.into_iter().enumerate().map(move |(n, line)| {
            let mut spans = vec![Span::styled(if n == 0 { mark } else { "   " }, warn().patch(bold()))];
            spans.extend(line.spans.into_iter().map(|span| span.style(style)));
            Line::from(spans)
        }).collect::<Vec<_>>()
    };
    let mut lines = row(" ! ", &head, warn());
    let whole = height == usize::MAX;
    let quiet = if whole { plain() } else { dim() };
    let mut body: Vec<Line> = match card {
        // Whole, a command reads like in an editor.
        Card::Permission { request, .. } if whole && matches!(request.kind, OwnedKind::Command(_)) =>
            what.iter().flat_map(|text| code::rows(&exact(text), Lang::Shell, "   ", width)).collect(),
        _ => what.iter().flat_map(|text| text.lines()).flat_map(|text| row("   ", text, quiet)).collect(),
    };
    let mut reason: Vec<Line> = note.iter().flat_map(|note| note.lines()).flat_map(|text| row("   ", text, dim())).collect();
    let mut summary: Vec<Line> = match card {
        // An empty row always parts it from the command.
        Card::Permission { summary: Some(text), .. } => row("   ", text, plain()).into_iter().chain([Line::default()]).collect(),
        _ => Vec::new(),
    };
    let mut gone = 0;
    if !whole {
        for part in [&mut body, &mut reason] {
            gone += part.len().saturating_sub(SHORT);
            part.truncate(SHORT);
        }
    }
    let buttons: Vec<[Span; 2]> = keys(def, card).into_iter()
        .map(|(name, what)| [Span::styled(format!(" {name} "), theme::pill()), Span::styled(format!(" {what}"), bold())]).collect();
    let row = |buttons: &[[Span<'static>; 2]]| {
        let mut spans = Vec::new();
        for button in buttons {
            spans.push(Span::raw("   "));
            spans.extend(button.iter().cloned());
        }
        Line::from(spans)
    };
    // One below the other where they do not fit beside each other.
    let mut choice = vec![row(&buttons)];
    if choice[0].width() > width { choice = buttons.iter().map(|button| row(std::slice::from_ref(button))).collect(); }
    // Every key shows, with fewer words when there is no room for a row each.
    if choice.len() > 1 && choice.len() + 2 > height {
        let short: Vec<[Span; 2]> = buttons.iter().map(|[key, what]| {
            let word = match what.content.trim() { "until the crew ends" | "until the session ends" => def.whole(), "no, say why" => "no", what => what };
            [key.clone(), Span::styled(format!(" {word}"), bold())]
        }).collect();
        choice = vec![row(&short)];
    }
    // The air goes first when there is little room, then the summary, then the reason, in which frag can warn, then the command.
    let mut head = lines.len();
    let more = |gone: usize| (gone > 0).then(|| Line::styled(format!("   … {gone} more rows · enter shows all"), warn()));
    while head + summary.len() + body.len() + reason.len() + usize::from(gone > 0) + choice.len() > height && !(body.is_empty() && reason.is_empty() && summary.is_empty()) {
        if summary.len() > 2 { summary.remove(summary.len() - 2); } else if !summary.is_empty() { summary.clear(); } else if reason.pop().is_none() { body.pop(); }
        gone += 1;
    }
    if head + usize::from(gone > 0) + choice.len() > height {
        let room = height.saturating_sub(choice.len() + 1);
        gone += head - room.min(head);
        lines.truncate(room);
        head = lines.len();
    }
    let mut spare = height.saturating_sub(head + summary.len() + body.len() + reason.len() + usize::from(gone > 0) + choice.len());
    let mut air = |lines: &mut Vec<Line>| if spare > 0 { spare -= 1; lines.push(Line::default()); };
    let mut end = Vec::new();
    air(&mut end);
    if !body.is_empty() || !reason.is_empty() || !summary.is_empty() { air(&mut lines); }
    lines.extend(summary);
    lines.extend(body);
    lines.extend(more(gone));
    if whole && !reason.is_empty() { lines.push(Line::default()); }
    lines.extend(reason);
    lines.extend(end);
    lines.extend(choice);
    lines
}
