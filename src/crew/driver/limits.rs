//! What the agents say when a quota is used up, and when it comes back (seconds since 1970).

use serde_json::Value;

use regex::Regex;
use std::sync::LazyLock;

/// Whether the error of a turn is about a quota.
pub(super) fn limited(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    ["usage limit", "rate limit", "rate_limit", "quota", "too many requests"].iter().any(|sign| error.contains(sign))
}

/// The end of "resets in 1h 5m 28s".
pub(super) fn reset_in(text: &str, now: i64) -> Option<i64> {
    static START: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:will reset|resets?) in\b").expect("valid regex"));
    static PART: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\s,]*(?:(?i:and)\s+)?(\d+)\s*([A-Za-z]+)").expect("valid regex"));
    let mut rest = &text[START.find(text)?.end()..];
    let mut reset = now;
    while let Some(part) = PART.captures(rest) {
        let unit = match part[2].to_ascii_lowercase().as_str() {
            "d" | "day" | "days" => 86_400,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            _ => break,
        };
        reset = reset.checked_add(part[1].parse::<i64>().ok()?.checked_mul(unit)?)?;
        rest = &rest[part[0].len()..];
    }
    (reset > now).then_some(reset)
}

/// When the last full window of Codex's limits ends.
pub(super) fn exhausted(limits: &Value) -> Option<i64> {
    ["primary", "secondary"].iter().map(|window| &limits[window])
        .filter(|window| window["usedPercent"].as_f64().is_some_and(|used| used >= 100.0))
        .filter_map(|window| window["resetsAt"].as_i64()).max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_used_up_quota_is_known_by_its_words() {
        for text in ["You've hit your usage limit.", "Rate limit exceeded", "Individual quota reached. Resets in 8m28s.",
            "error 429: Too Many Requests"] {
            assert!(limited(text), "{text}");
        }
        assert!(!limited("the test failed with exit 1"));
    }

    #[test]
    fn a_reset_is_read_from_the_text() {
        for (text, seconds) in [("Individual quota reached. Resets in 8m28s.", 8 * 60 + 28), ("Resets in 1h5m28s.", 3600 + 5 * 60 + 28),
            ("It will reset in 2d 3hrs, 10 mins and 5 secs.", 2 * 86400 + 3 * 3600 + 10 * 60 + 5)] {
            assert_eq!(reset_in(text, 1_000), Some(1_000 + seconds), "{text}");
        }
        for text in ["Resets in 5 months.", "Resets in 10ms.", "Resets soon."] { assert_eq!(reset_in(text, 1_000), None, "{text}"); }
    }

    #[test]
    fn only_a_full_window_says_when_it_ends() {
        let window = |used: f64, at: i64| json!({"usedPercent":used,"resetsAt":at});
        assert_eq!(exhausted(&json!({"primary":window(100.0, 500),"secondary":window(100.0, 900)})), Some(900));
        assert_eq!(exhausted(&json!({"primary":window(100.0, 500),"secondary":window(40.0, 900)})), Some(500));
        assert_eq!(exhausted(&json!({"primary":window(99.0, 500),"secondary":null})), None);
    }
}
