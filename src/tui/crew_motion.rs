//! What moves in the crew window while somebody works: the mark turns and a light runs over the words.

use super::theme::{accent, bold, plain};
use ratatui::text::{Line, Span};
use ratatui::style::Style;

/// A gap that runs round a block of dots. Fonts for terminals have these, unlike half circles, which come from another font in another size.
const MARKS: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];
/// Time of one step.
pub(super) const STEP: u64 = 100;
/// Cells of the light, and of the dark between two passes.
const LIGHT: usize = 4;
const DARK: usize = 14;

/// The step the window draws now. Tests stand still.
pub(super) fn step() -> usize { if cfg!(test) { 0 } else { (crate::model::now_ms() / STEP as i64) as usize } }

pub(super) fn mark(step: usize) -> &'static str { MARKS[step % MARKS.len()] }

/// What somebody does now: the turning mark and its words with the light.
pub(super) fn now(words: &str) -> Line<'static> {
    let step = step();
    let mut spans = vec![Span::styled(format!("  {} ", mark(step)), accent())];
    spans.extend(lit(words, step));
    Line::from(spans)
}

/// Whether a line is one of those that move. It is no text to select: it would be another at the next step.
pub(super) fn is(line: &Line) -> bool { line.spans.first().is_some_and(|span| MARKS.iter().any(|mark| span.content.trim().starts_with(mark))) }

/// The words with the light where it is at this step.
pub(super) fn lit(text: &str, step: usize) -> Vec<Span<'static>> {
    let whole = Span::raw(text);
    let letters: Vec<&str> = whole.styled_graphemes(Style::new()).map(|letter| letter.symbol).collect();
    let head = step % (letters.len() + LIGHT + DARK);
    let (from, to) = (head.saturating_sub(LIGHT).min(letters.len()), head.min(letters.len()));
    [(0..from, plain()), (from..to, accent().patch(bold())), (to..letters.len(), plain())].into_iter()
        .filter(|(part, _)| !part.is_empty()).map(|(part, style)| Span::styled(letters[part].concat(), style)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_light_runs_over_the_words_and_leaves_them_as_they_are() {
        let text = "upravuje súbor ✓";
        let mut lights = 0;
        for step in 0..60 {
            let spans = lit(text, step);
            assert_eq!(spans.iter().map(|span| span.content.as_ref()).collect::<String>(), text);
            lights += usize::from(spans.iter().any(|span| span.style == accent().patch(bold())));
        }
        assert!(lights > 20 && lit(text, 0).len() == 1 && lit("", 7).is_empty());
        assert!(MARKS.iter().all(|mark| Span::raw(*mark).width() == 1), "the names beside it stand still");
        assert_eq!((mark(0), mark(1), mark(8)), ("⣾", "⣽", "⣾"));
    }
}
