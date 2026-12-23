//! How far the roles are and how it went, below the lines of the conversation and in the detail of a job.

use super::crew_motion;
use super::crew_talk::{COLUMNS, role_name, ruled, span};
use super::theme::{self, accent, bold, dim, ok, plain, warn};
use super::ui::head_fit;
use crate::cli::plain as printable;
use crate::crew::driver::StepState;
use crate::crew::progress::{Part, Plan};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

/// Rows of the summary, and names of files in one of them.
const PARTS: usize = 6;
const FILES: usize = 3;

/// A bar of `cells`. Something is never none, and only all of it is all.
pub(super) fn bar(part: u64, whole: u64, cells: usize) -> [Span<'static>; 2] {
    let whole = whole.max(1);
    let full = (part.min(whole) as f64 / whole as f64 * cells as f64).round() as usize;
    let full = if part >= whole { cells } else { full.clamp(usize::from(part > 0), cells.saturating_sub(1)) };
    [Span::styled("━".repeat(full), accent()), Span::styled("─".repeat(cells - full), theme::line())]
}

/// The step a role is at: `━━━━━━────  3 of 5  the page`. `said` stands there once all steps are done.
pub(super) fn step(plan: &Plan, said: Option<&str>, width: usize) -> Line<'static> {
    let (done, all) = (plan.done(), plan.0.len());
    let count = format!("  {done} of {all}  ");
    let text = plan.present().map(|step| step.text.as_str()).or(said).unwrap_or_default();
    let mut spans = vec![Span::raw("    ")];
    spans.extend(bar(done as u64, all as u64, 10));
    let text = head_fit(&printable(text), width.saturating_sub(14 + count.width()));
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

/// What each role did in a long turn, a row each.
pub(super) fn story((took, parts): &(i64, Vec<Part>), width: usize) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(vec![Span::styled("  How it went", bold()), Span::styled(format!(" · {}", span(*took)), dim())])];
    let shown = if parts.len() > PARTS { PARTS - 1 } else { parts.len() };
    let names = parts[..shown].iter().map(|part| part.role.width()).max().unwrap_or(0);
    let width = width.min(COLUMNS);
    for part in &parts[..shown] {
        let clock = chrono::DateTime::from_timestamp_millis(part.at).map(|at| at.with_timezone(&chrono::Local).format("%H:%M").to_string()).unwrap_or_default();
        let mut spans = vec![Span::styled(format!("  {clock}  "), dim()), Span::raw(format!("{:<names$}  ", role_name(&part.role)))];
        let mut room = width.saturating_sub(spans.iter().map(Span::width).sum());
        // How the tests ended is worth more than their whole line, and both more than the rest.
        let tests: Vec<_> = part.tests.iter().rev().take(2).rev().map(|(line, exit)| {
            let (how, style) = if *exit == 0 { ("passed".to_owned(), ok()) } else { (format!("failed (exit {exit})"), warn()) };
            (printable(line).into_owned(), how, style)
        }).collect();
        let each = room / tests.len().max(1);
        let tests: Vec<Span> = tests.into_iter().enumerate().flat_map(|(at, (line, how, style))| {
            let sep = if at > 0 { " · " } else { "" };
            let line = head_fit(&line, each.saturating_sub(sep.len() + 2 + how.width()).min(40));
            [Span::styled(format!("{sep}{line}: "), dim()), Span::styled(how, style)]
        }).collect();
        room = room.saturating_sub(tests.iter().map(Span::width).sum());
        let files = first(&part.files, FILES);
        let mut did = [part.what.as_str(), files.as_str()].into_iter().filter(|text| !text.is_empty()).collect::<Vec<_>>();
        // Both do not fit: the files are what came of it.
        if did.len() == 2 && did.iter().map(|text| text.width()).sum::<usize>() + 5 > room && files.width() + 15 > room { did.remove(0); }
        let both = did.len() == 2;
        let sep = if tests.is_empty() || did.is_empty() { "" } else { " · " };
        room = room.saturating_sub(sep.width());
        let did = if both { format!("{}: {files}", head_fit(&printable(did[0]), room.saturating_sub(files.width() + 2))) } else { head_fit(&printable(&did.concat()), room) };
        if !did.is_empty() && room > 8 { spans.push(Span::styled(format!("{did}{sep}"), dim())); }
        spans.extend(tests);
        lines.push(Line::from(spans));
    }
    if shown < parts.len() { lines.push(Line::styled(format!("  and {} more", parts.len() - shown), dim())); }
    lines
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
    fn a_story_keeps_the_tests_in_sight_and_folds_the_rest() {
        let part = |what: &str, files: &[&str], tests: &[(&str, i64)]| Part { at: 0, role: "executor".into(), what: what.into(),
            files: files.iter().map(|file| file.to_string()).collect(), tests: tests.iter().map(|(line, exit)| (line.to_string(), *exit)).collect() };
        let whole = (24 * 60_000, vec![part("server and API", &["a.js", "b.js", "c.js", "d.js"], &[("node --test", 1)]), part("", &[], &[("node --test", 0)])]);
        let lines: Vec<String> = story(&whole, 100).iter().map(text).collect();
        assert_eq!(lines[0], "  How it went · 24 min");
        assert_eq!(&lines[1][9..], "Executor  server and API: a.js, b.js, c.js and 1 more · node --test: failed (exit 1)");
        assert_eq!(&lines[2][9..], "Executor  node --test: passed");
        for width in [20, 40, 60] { assert!(story(&whole, width).iter().all(|line| line.width() <= width.max(48)), "{width}"); }
        let many = (24 * 60_000, (0..9).map(|_| part("x", &[], &[])).collect::<Vec<_>>());
        let lines = story(&many, 100);
        assert_eq!((lines.len(), text(&lines[6]).as_str()), (7, "  and 4 more"));
    }
}
