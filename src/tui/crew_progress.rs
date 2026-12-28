//! How far the roles are and how it went, below the lines of the conversation and in the detail of a job.

use super::crew_motion;
use super::crew_talk::{COLUMNS, ruled, span, tokens};
use super::theme::{self, accent, bold, dim, ok, plain, warn};
use super::ui::{head_fit, plural};
use crate::cli::plain as printable;
use crate::crew::driver::StepState;
use crate::crew::progress::{Part, Plan, Story};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

/// Names of files in a row of the summary.
const FILES: usize = 3;

/// A bar of `cells`. Something is never none, and only all of it is all.
pub(super) fn bar(part: u64, whole: u64, cells: usize) -> [Span<'static>; 2] {
    let whole = whole.max(1);
    let full = (part.min(whole) as f64 / whole as f64 * cells as f64).round() as usize;
    let full = if part >= whole { cells } else { full.clamp(usize::from(part > 0), cells.saturating_sub(1)) };
    [Span::styled("━".repeat(full), accent()), Span::styled("─".repeat(cells - full), theme::line())]
}

/// The step a role is at: `━━━━━━────  3 of 5  the page`.
pub(super) fn step(plan: &Plan, indent: usize, width: usize) -> Line<'static> {
    let (done, all) = (plan.done(), plan.0.len());
    let count = format!("  {done} of {all}  ");
    let text = plan.present().map(|step| step.text.as_str()).unwrap_or_default();
    let mut spans = vec![Span::raw(" ".repeat(indent))];
    spans.extend(bar(done as u64, all as u64, 10));
    let text = head_fit(&printable(text), width.saturating_sub(indent + 10 + count.width()));
    spans.extend([Span::styled(count, plain()), Span::styled(text, dim())]);
    Line::from(spans)
}

/// All steps of a job. `runs`: its role works on it now.
pub(super) fn steps(plan: &Plan, runs: bool, width: usize) -> Vec<Line<'static>> {
    if plan.0.is_empty() { return Vec::new(); }
    let mut lines = vec![ruled(vec![Span::styled("Steps", bold())], &format!("{}/{}", plan.done(), plan.0.len()), width)];
    let times: Vec<String> = plan.0.iter().map(|step| step.ms.map_or_else(String::new, span)).collect();
    let time = times.iter().map(|time| time.width()).max().unwrap_or(0);
    let room = width.min(COLUMNS).saturating_sub(4 + if time > 0 { time + 2 } else { 0 });
    let texts: Vec<String> = plan.0.iter().map(|step| head_fit(&printable(&step.text), room)).collect();
    let widest = texts.iter().map(|text| text.width()).max().unwrap_or(0);
    lines.extend(plan.0.iter().zip(texts).zip(times).map(|((step, text), ms)| {
        let gap = " ".repeat(widest - text.width() + 2);
        let (mark, how, text) = match step.state {
            StepState::Done => ("✓", ok(), vec![Span::raw(text)]),
            StepState::Doing if runs => { let at = crew_motion::step(); (crew_motion::mark(at), accent(), crew_motion::lit(&text, at)) }
            // Nobody is at it any more.
            StepState::Doing | StepState::Todo => ("·", dim(), vec![Span::styled(text, dim())]),
        };
        let mut spans = vec![Span::styled(format!("  {mark} "), how)];
        spans.extend(text);
        if !ms.is_empty() { spans.push(Span::styled(format!("{gap}{ms:>time$}"), dim())); }
        Line::from(spans)
    }));
    lines
}

/// `and 2 more` behind the first of many.
fn first(names: &[String], most: usize) -> String {
    let shown = names.iter().take(most).cloned().collect::<Vec<_>>().join(", ");
    if names.len() > most { format!("{shown} and {} more", names.len() - most) } else { shown }
}

/// How a turn went, in one line. `points`: what it left open. `open`: its rows stand below.
pub(super) fn went(story: &Story, points: usize, open: bool, width: usize) -> Line<'static> {
    let tests = story.passed.map(|passed| if passed { ("tests passed".to_owned(), dim()) } else { ("tests failed".to_owned(), warn()) });
    let work = match (story.jobs, story.commands) {
        (0, 0) => None,
        (0, commands) => Some(plural(commands, "command", "commands")),
        (jobs, _) => Some(plural(jobs, "job", "jobs")),
    };
    let left = (points > 0).then(|| (format!("! {} not finished", plural(points, "point", "points")), warn()));
    let used = tokens(story.tokens).map(|used| (format!("{used} tokens"), dim()));
    let mut bits: Vec<Option<(String, Style)>> = vec![story.took.map(|took| (span(took), dim())), work.map(|work| (work, dim())), used, tests, left];
    let (mark, title) = (if open { "  ▾ " } else { "  ▸ " }, "How it went");
    let wide = |bits: &[Option<(String, Style)>]| mark.width() + title.width() + bits.iter().flatten().map(|(text, _)| text.width() + 3).sum::<usize>();
    // The least telling gives way first. What went wrong stays.
    for at in if story.passed == Some(false) { [1, 0, 2, 3] } else { [3, 1, 0, 2] } {
        if wide(&bits) > width { bits[at] = None; }
    }
    let mut spans = vec![Span::raw(mark), Span::styled(title, bold())];
    spans.extend(bits.into_iter().flatten().flat_map(|(text, style)| [Span::styled(" · ", dim()), Span::styled(text, style)]));
    Line::from(spans)
}

/// What came of a job in the room there is: its files and how the tests ended, or else what it was told. `word`: how it stands
/// when it is not done.
pub(super) fn did(part: &Part, word: Option<&str>, room: usize) -> Vec<Span<'static>> {
    let mut spans: Vec<Span> = word.map(|word| Span::styled(word.to_owned(), warn())).into_iter().collect();
    let sep = |spans: &[Span]| if spans.is_empty() { "" } else { " · " };
    let used = |spans: &[Span]| spans.iter().map(Span::width).sum::<usize>();
    // How the tests ended is worth more than their whole line, and both more than the rest.
    let tests: Vec<_> = part.tests.iter().rev().take(2).rev().map(|(line, exit)| {
        let (how, style) = if *exit == 0 { ("passed".to_owned(), ok()) } else { (format!("failed (exit {exit})"), warn()) };
        (printable(line).into_owned(), how, style)
    }).collect();
    let whole = room.saturating_sub(used(&spans) + sep(&spans).width());
    // Two that would only name how they ended give way to the last.
    let ends = tests.iter().map(|(_, how, _)| how.width() + 12).sum::<usize>();
    let tests = if tests.len() > 1 && ends > whole { tests[1..].to_vec() } else { tests };
    let each = whole / tests.len().max(1);
    let tests: Vec<Span> = tests.into_iter().enumerate().flat_map(|(at, (line, how, style))| {
        let sep = if at > 0 { " · " } else { "" };
        let line = head_fit(&line, each.saturating_sub(sep.width() + 2 + how.width()).min(40));
        [Span::styled(format!("{sep}{line}: "), dim()), Span::styled(how, style)]
    }).collect();
    let text = match (part.files.is_empty(), tests.is_empty()) {
        (false, _) => first(&part.files, FILES),
        (true, true) => part.what.clone(),
        (true, false) => String::new(),
    };
    let left = room.saturating_sub(used(&spans) + sep(&spans).width() + used(&tests) + if tests.is_empty() { 0 } else { 3 });
    if !text.is_empty() && left > 8 { spans.push(Span::styled(format!("{}{}", sep(&spans), head_fit(&printable(&text), left)), dim())); }
    if !tests.is_empty() { spans.extend(Some(sep(&spans)).filter(|sep| !sep.is_empty()).map(|sep| Span::styled(sep, dim()))); }
    spans.extend(tests);
    spans
}

/// Of a context: `58k of 258k`, or only what is known.
pub(super) fn filled(context: &crate::crew::ContextUse) -> Option<String> {
    let used = crate::crew::amount(context.used?);
    Some(context.size.map_or(used.clone(), |size| format!("{used} of {}", crate::crew::amount(size))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(line: &Line) -> String { line.spans.iter().map(|span| span.content.as_ref()).collect() }

    #[test]
    fn a_bar_shows_that_there_is_something_and_that_something_is_left() {
        let cells = |part, whole| bar(part, whole, 10)[0].content.chars().count();
        assert_eq!([cells(0, 5), cells(3, 5), cells(5, 5), cells(1, 1000), cells(999, 1000), cells(7, 5), cells(0, 0)], [0, 6, 10, 1, 9, 10, 0]);
    }

    #[test]
    fn one_line_says_how_a_turn_went_at_every_width() {
        let story = |passed| Story { took: Some(24 * 60_000), jobs: 5, commands: 2, tokens: Default::default(), passed, parts: Vec::new() };
        let line = |passed, points, width| text(&went(&story(passed), points, false, width));
        assert_eq!(line(Some(true), 0, 100), "  ▸ How it went · 24 min · 5 jobs · tests passed");
        assert_eq!(line(None, 2, 100), "  ▸ How it went · 24 min · 5 jobs · ! 2 points not finished");
        assert_eq!(line(Some(true), 1, 50), "  ▸ How it went · 24 min · ! 1 point not finished");
        assert_eq!(line(Some(false), 0, 34), "  ▸ How it went · tests failed");
        assert_eq!(text(&went(&Story { jobs: 0, took: None, ..story(None) }, 0, true, 100)), "  ▾ How it went · 2 commands");
    }

    #[test]
    fn a_row_keeps_the_tests_in_sight() {
        let part = |what: &str, files: &[&str], tests: &[(&str, i64)]| Part { job: Some(1), at: 0, role: "executor".into(), agent: None, what: what.into(),
            files: files.iter().map(|file| file.to_string()).collect(), tests: tests.iter().map(|(line, exit)| (line.to_string(), *exit)).collect(), took: 0, tokens: Default::default() };
        let row = |part: &Part, word, room| text(&Line::from(did(part, word, room)));
        let whole = part("server and API", &["a.js", "b.js", "c.js", "d.js"], &[("node --test", 1)]);
        assert_eq!(row(&whole, None, 80), "a.js, b.js, c.js and 1 more · node --test: failed (exit 1)");
        assert_eq!(row(&whole, Some("partial"), 80), "partial · a.js, b.js, c.js and 1 more · node --test: failed (exit 1)");
        assert_eq!(row(&part("check it", &[], &[("node --test", 0)]), None, 80), "node --test: passed");
        assert_eq!(row(&part("server and API", &[], &[]), None, 80), "server and API");
        let twice = part("", &[], &[("cargo test -p a", 101), ("cargo test -p b", 1)]);
        assert_eq!(row(&twice, None, 30), "cargo test -…: failed (exit 1)");
        for room in [25, 40, 60] { assert!(row(&whole, None, room).contains("failed (exit 1)") && row(&whole, None, room).width() <= room, "{room}"); }
    }
}
