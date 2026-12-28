//! Styles and text formats of the TUI.
//! Uses the terminal ANSI palette, but for the soft background of `chat_user`. With `NO_COLOR` set, only text modifiers remain.

use crate::model::AgentKind;
use std::sync::OnceLock;
use chrono::{DateTime, Datelike, Local, NaiveDate};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

pub fn colored() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()))
}

fn fg(c: Color) -> Style {
    if colored() { Style::new().fg(c) } else { Style::new() }
}

pub fn plain() -> Style {
    Style::new()
}
pub fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}
/// Text on a border: the default color, not the border's.
pub fn on_border() -> Style {
    Style::new().fg(Color::Reset)
}
pub fn italic() -> Style {
    Style::new().add_modifier(Modifier::ITALIC)
}
/// Markers and focused frames.
pub fn accent() -> Style {
    fg(Color::Blue)
}
/// A key in a hint line.
pub fn key() -> Style {
    accent().add_modifier(Modifier::BOLD)
}
pub fn brand() -> Style {
    fg(Color::LightMagenta).add_modifier(Modifier::BOLD)
}
/// Borders and rules.
pub fn line() -> Style {
    fg(Color::DarkGray)
}
/// Why a session is hidden.
pub fn warn() -> Style {
    fg(Color::Yellow)
}
pub fn ok() -> Style {
    fg(Color::Green).add_modifier(Modifier::BOLD)
}
pub fn err() -> Style {
    fg(Color::Red).add_modifier(Modifier::BOLD)
}
/// Lines of a diff.
pub fn added() -> Style {
    fg(Color::Green)
}
pub fn removed() -> Style {
    fg(Color::Red)
}
/// The user's messages.
pub fn you() -> Style {
    fg(Color::Green).add_modifier(Modifier::BOLD)
}
/// Behind the user's own words in a crew: the terminal's background, a little lighter or darker. Without a color
/// where the terminal does not say its own or shows only 16.
pub fn chat_user() -> Style {
    static BAND: OnceLock<Style> = OnceLock::new();
    *BAND.get_or_init(|| {
        let var = |name| std::env::var(name).unwrap_or_default().to_ascii_lowercase();
        let (term, color) = (var("TERM"), var("COLORTERM"));
        let exact = color.contains("truecolor") || color.contains("24bit") || term.contains("direct") || term.contains("truecolor");
        let [_, background, _] = crate::host::colors::known().0;
        background.filter(|_| colored() && exact).map_or(Style::new(), |rgb| Style::new().bg(soft(rgb)))
    })
}
/// The user's own words: bold where no background marks them.
pub fn chat_text() -> Style {
    if chat_user().bg.is_some() { plain() } else { bold() }
}
fn soft(rgb: [u8; 3]) -> Color {
    let light = rgb.iter().zip([0.299, 0.587, 0.114]).map(|(v, part)| f32::from(*v) * part).sum::<f32>() >= 127.5;
    let [r, g, b] = rgb.map(|v| (0.89 * f32::from(v) + if light { 0.0 } else { 0.11 * 255.0 }).round() as u8);
    Color::Rgb(r, g, b)
}
pub fn agent(a: AgentKind) -> Style {
    fg(match a {
        AgentKind::Claude => Color::LightYellow,
        AgentKind::Codex => Color::LightCyan,
        AgentKind::Agy => Color::LightMagenta,
        AgentKind::Copilot => Color::LightGreen,
    })
}
/// The `btw` label of a side question: like a marker, but italic so it stands out without color.
pub fn side() -> Style {
    accent().add_modifier(Modifier::BOLD | Modifier::ITALIC)
}
/// The active tab: accent background, text in the terminal's background color.
pub fn pill() -> Style {
    filled(accent())
}
pub fn filled(style: Style) -> Style {
    style.add_modifier(Modifier::REVERSED | Modifier::BOLD)
}
/// A search match inside a snippet.
pub fn hit() -> Style {
    let s = Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD);
    if colored() { s.fg(Color::Yellow) } else { s }
}
/// The selected row and the focused form value.
pub fn selected() -> Style {
    if colored() {
        Style::new().bg(Color::DarkGray).fg(Color::White).add_modifier(Modifier::BOLD)
    } else {
        Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
    }
}

/// What a part of code is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code { Plain, Comment, Text, Number, Word, Call, Name, Mark, Joint }

pub fn code(code: Code) -> Style {
    match code {
        Code::Plain => plain(),
        Code::Comment => dim().add_modifier(Modifier::ITALIC),
        Code::Text => fg(Color::Green),
        Code::Number => fg(Color::Yellow),
        Code::Word => fg(Color::Magenta),
        Code::Call => fg(Color::Blue),
        Code::Name => fg(Color::Cyan),
        Code::Mark => fg(Color::Yellow).add_modifier(Modifier::BOLD),
        Code::Joint => fg(Color::Red),
    }
}

/// What the mouse is on, letters and the spaces between them, where a click would do something. Their background stays as it is. Keys have the accent and
/// some themes have it close to the text, so neither would show: these get a color of their own and a line below.
pub fn hover() -> Style {
    let line = Style::new().add_modifier(Modifier::UNDERLINED);
    if colored() { line.fg(Color::Yellow).add_modifier(Modifier::BOLD).remove_modifier(Modifier::DIM) } else { line }
}
/// The same for a key drawn as a button: it is filled with the color of the text instead of the accent. A line below its
/// letter would have the color of the background, which hardly shows on some themes.
pub fn hover_button() -> Style {
    if colored() { Style::new().fg(Color::Reset) } else { Style::new().add_modifier(Modifier::UNDERLINED).remove_modifier(Modifier::REVERSED) }
}

/// Secondary text.
pub fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}
/// The empty part of a progress bar.
pub fn track() -> Style {
    fg(Color::DarkGray)
}
/// How much of a quota is used, from 0 to 1: yellow from 75 %, red from 90 %.
pub fn quota(used: f64) -> Style {
    if used >= 0.9 { err() } else if used >= 0.75 { warn() } else { ok() }
}
/// The agents a session lives in, each once, in chain order: `Claude, Codex`.
pub fn agents(chain: &[AgentKind]) -> Vec<Span<'static>> {
    let mut seen: Vec<AgentKind> = Vec::new();
    for a in chain {
        if !seen.contains(a) {
            seen.push(*a);
        }
    }
    let mut out = Vec::new();
    for (i, a) in seen.into_iter().enumerate() {
        if i > 0 {
            out.push(Span::raw(", "));
        }
        out.push(Span::styled(a.name(), agent(a)));
    }
    out
}

/// The width of the column with `agent_letters`.
pub const LETTERS: usize = 10;

/// One letter for each agent a session lives in, side by side, then `W` for a crew or `S` for Solo, and `W→S` for a crew that became
/// Solo: `C X W→S`. `own`: what it is, and whether it has been the other one. `tight` leaves the spaces between the agents out, as does
/// a session with all of it, which would not fit in `LETTERS`.
pub fn agent_letters(used: &[AgentKind], own: Option<(&'static str, bool)>, tight: bool) -> Vec<Span<'static>> {
    let tight = tight || used.len() * 2 + own.map_or(0, |(_, turned)| if turned { 3 } else { 1 }) > LETTERS;
    let mut out = Vec::new();
    for a in AgentKind::ALL.into_iter().filter(|a| used.contains(a)) {
        if !tight && !out.is_empty() { out.push(Span::raw(" ")); }
        out.push(Span::styled(a.short().to_string(), agent(a)));
    }
    if let Some((now, turned)) = own {
        if !out.is_empty() { out.push(Span::raw(" ")); }
        if turned { out.push(Span::raw(if now == "S" { "W→" } else { "S→" })); }
        out.push(Span::styled(now, bold()));
    }
    out
}

/// Why a session is hidden, in words (`curation::reason` codes).
pub fn hidden_label(reason: &str) -> &str {
    match reason {
        "one-shot" => "one-shot run",
        "no-task" => "no task",
        "smoke-test" => "test prompt",
        "no-reply" => "no reply",
        "copy" => "shorter copy",
        r => r,
    }
}

/// Estimated tokens as `22k tok`, or `<1k tok`.
pub fn tokens(n: i64) -> String {
    format!("{} tok", token_amount(n))
}

/// Compact value for a column that already names the unit.
pub fn token_amount(n: i64) -> String {
    if n < 1000 { "<1k".into() } else { format!("{}k", (n + 500) / 1000) }
}

fn local(ms: i64) -> Option<DateTime<Local>> {
    DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(&Local))
}

/// `just now`, `5 min ago`, `3 h ago`, `yesterday`, `4 days ago`, then a date: `Nov 21`.
pub fn last_active(ms: Option<i64>, now_ms: i64) -> String {
    let (Some(t), Some(now)) = (ms.and_then(local), local(now_ms)) else { return "–".into() };
    let secs = (now_ms - ms.unwrap_or(now_ms)).max(0) / 1000;
    let days = (now.date_naive() - t.date_naive()).num_days();
    match (secs, days) {
        (0..=59, _) => "just now".into(),
        (60..=3599, _) => format!("{} min ago", secs / 60),
        (_, ..=0) => format!("{} h ago", secs / 3600),
        (_, 1) => "yesterday".into(),
        (_, 2..=6) => format!("{days} days ago"),
        _ if t.year() == now.year() => t.format("%b %-d").to_string(),
        _ => t.format("%b %-d, %Y").to_string(),
    }
}

/// Date and time of a message: `Nov 28 11:51`; from another year only the date, `2025-12-03`,
/// so it fits the 12-column time column.
pub fn stamp(ms: i64, now_ms: i64) -> String {
    let (Some(t), Some(now)) = (local(ms), local(now_ms)) else { return String::new() };
    if t.year() == now.year() { t.format("%b %-d %H:%M").to_string() } else { t.format("%Y-%m-%d").to_string() }
}

/// Time in a message head, with the date only when it changes: `Nov 28, 11:38`, then `11:51`.
pub fn head_time(ms: i64, day: &mut Option<NaiveDate>, now_ms: i64) -> String {
    let (Some(t), Some(now)) = (local(ms), local(now_ms)) else { return String::new() };
    let d = t.date_naive();
    let s = if *day == Some(d) {
        t.format("%H:%M")
    } else if t.year() == now.year() {
        t.format("%b %-d, %H:%M")
    } else {
        t.format("%Y-%m-%d %H:%M")
    };
    *day = Some(d);
    s.to_string()
}

/// `Nov 24, 09:12`.
pub fn date_time(ms: i64) -> String {
    local(ms).map(|t| t.format("%b %-d, %H:%M").to_string()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_letters_of_a_session_stand_side_by_side() {
        let shown = |used: &[AgentKind], own, tight| agent_letters(used, own, tight).iter().map(|span| span.content.as_ref()).collect::<String>();
        let all = AgentKind::ALL;
        assert_eq!(shown(&[], Some(("W", false)), false), "W");
        assert_eq!(shown(&[AgentKind::Agy, AgentKind::Claude], None, false), "C A");
        assert_eq!((shown(&all[..2], Some(("S", true)), false), shown(&all, Some(("W", false)), false)), ("C X W→S".into(), "C X A G W".into()));
        assert_eq!((shown(&all, Some(("S", true)), false), shown(&all, Some(("W", true)), true)), ("CXAG W→S".into(), "CXAG S→W".into()));
    }
    use chrono::{Duration, TimeZone};

    #[test]
    fn last_active_reads_naturally() {
        let now = Local.with_ymd_and_hms(2026, 11, 28, 15, 0, 0).unwrap();
        let ago = |d: Duration| Some((now - d).timestamp_millis());
        let n = now.timestamp_millis();
        assert_eq!(last_active(ago(Duration::seconds(20)), n), "just now");
        assert_eq!(last_active(ago(Duration::minutes(12)), n), "12 min ago");
        assert_eq!(last_active(ago(Duration::hours(3)), n), "3 h ago");
        assert_eq!(last_active(ago(Duration::hours(20)), n), "yesterday");
        assert_eq!(last_active(ago(Duration::days(4)), n), "4 days ago");
        assert_eq!(last_active(ago(Duration::days(10)), n), "Nov 18");
        assert_eq!(last_active(ago(Duration::days(400)), n), "Oct 24, 2025");
        assert_eq!(last_active(None, n), "–");
    }

    #[test]
    fn the_soft_background_stays_near_the_terminals_own() {
        assert_eq!(soft([35, 34, 31]), Color::Rgb(59, 58, 56));
        assert_eq!(soft([250, 250, 250]), Color::Rgb(223, 223, 223));
        assert_eq!(chat_user(), Style::new(), "no terminal was asked in a test");
    }

    #[test]
    fn sizes_and_labels() {
        assert_eq!(tokens(400), "<1k tok");
        assert_eq!(tokens(21_600), "22k tok");
        assert_eq!(hidden_label("one-shot"), "one-shot run");
        assert_eq!(hidden_label("subagent"), "subagent");
        let names: Vec<String> = agents(&[AgentKind::Claude, AgentKind::Codex, AgentKind::Claude]).iter().map(|s| s.content.to_string()).collect();
        assert_eq!(names.concat(), "Claude, Codex");
    }
}
