//! Styles and text formats of the TUI.
//!
//! Only the OSC 11 background in chat_user may use RGB. The terminal sets the 16 ANSI colors,
//! light or dark. Palette 0, 7 and 15 are never a text color on the default background, because
//! light themes may set them to the background color; palette 8 and 15 only appear together
//! (selection and chat fallback), a pair every theme keeps apart. With `NO_COLOR` set, only bold, italic and
//! reversed text remain.

use crate::model::AgentKind;
use chrono::{DateTime, Datelike, Local, NaiveDate};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use std::sync::OnceLock;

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
/// The user's messages.
pub fn you() -> Style {
    fg(Color::Green).add_modifier(Modifier::BOLD)
}
pub fn agent(a: AgentKind) -> Style {
    fg(match a {
        AgentKind::Claude => Color::LightYellow,
        AgentKind::Codex => Color::LightCyan,
        AgentKind::Agy => Color::LightMagenta,
    })
}
pub fn effort(value: &str) -> Style {
    match value {
        "minimal" | "low" => fg(Color::Cyan),
        "medium" => fg(Color::Green),
        "" => dim(),
        _ => warn(),
    }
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

static CHAT_BG: OnceLock<Color> = OnceLock::new();

pub(super) fn set_chat_background(rgb: [u8; 3]) {
    let _ = CHAT_BG.set(soft_background(rgb));
}

fn soft_background([r, g, b]: [u8; 3]) -> Color {
    let luminance = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
    let target = if luminance < 127.5 { 255.0 } else { 0.0 };
    let mix = |v: u8| (0.88 * v as f32 + 0.12 * target).round() as u8;
    Color::Rgb(mix(r), mix(g), mix(b))
}

pub fn chat_user() -> Style {
    chat_style(colored(), CHAT_BG.get().copied())
}

fn chat_style(color: bool, bg: Option<Color>) -> Style {
    if !color { bold() }
    else if let Some(bg) = bg { Style::new().bg(bg) }
    else { Style::new().bg(Color::DarkGray).fg(Color::White) }
}

/// A part of the selected row: secondary text and borders must stay readable on its background.
pub fn on_selected(style: Style) -> Style {
    let style = style.remove_modifier(Modifier::DIM);
    if style.fg == Some(Color::DarkGray) { style.fg(Color::White) } else { style }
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
    agent_labels(chain, ", ", AgentKind::name)
}

pub fn agent_codes(chain: &[AgentKind]) -> Vec<Span<'static>> {
    agent_labels(chain, " ", |a| match a {
        AgentKind::Claude => "CL",
        AgentKind::Codex => "CX",
        AgentKind::Agy => "AG",
    })
}

fn agent_labels(chain: &[AgentKind], separator: &'static str, label: impl Fn(AgentKind) -> &'static str) -> Vec<Span<'static>> {
    let mut seen: Vec<AgentKind> = Vec::new();
    for a in chain {
        if !seen.contains(a) {
            seen.push(*a);
        }
    }
    let mut out = Vec::new();
    for (i, a) in seen.into_iter().enumerate() {
        if i > 0 {
            out.push(Span::raw(separator));
        }
        out.push(Span::styled(label(a), agent(a)));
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
    use chrono::{Duration, TimeZone};

    #[test]
    fn chat_background_tracks_the_terminal() {
        let dark = soft_background([0; 3]);
        assert_eq!(dark, Color::Rgb(31, 31, 31));
        assert_eq!(soft_background([255; 3]), Color::Rgb(224, 224, 224));
        assert_eq!(soft_background([0, 255, 0]), Color::Rgb(0, 224, 0));
        assert_eq!(soft_background([25, 30, 40]), Color::Rgb(53, 57, 66));
        assert_eq!(chat_style(true, Some(dark)), Style::new().bg(dark));
        assert_eq!(chat_style(true, None), Style::new().bg(Color::DarkGray).fg(Color::White));
        assert_eq!(chat_style(false, Some(dark)), bold());
    }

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
    fn sizes_and_labels() {
        assert_eq!(tokens(400), "<1k tok");
        assert_eq!(tokens(21_600), "22k tok");
        assert_eq!(hidden_label("one-shot"), "one-shot run");
        assert_eq!(hidden_label("subagent"), "subagent");
        let names: Vec<String> = agents(&[AgentKind::Claude, AgentKind::Codex, AgentKind::Claude]).iter().map(|s| s.content.to_string()).collect();
        assert_eq!(names.concat(), "Claude, Codex");
    }
}
