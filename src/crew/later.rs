//! What a crew goes on with by itself: a goal it works on until it is met, and messages that come at their time.

use super::db::Command;
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Days, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use serde::{Deserialize, Serialize};

/// After so many rounds, or tokens without those of a cache, frag asks whether to go on with a goal.
pub const GOAL_ROUNDS: u32 = 10;
pub const GOAL_TOKENS: u64 = 500_000;
pub const MAX_TIMERS: usize = 10;

const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;
/// A forgotten loop ends after this.
pub const LOOP_ENDS: i64 = 7 * DAY;
/// What was due longer ago has missed its time.
pub const LATE: i64 = 60 * MINUTE;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Goal {
    pub text: String,
    /// Since the user said so last.
    pub rounds: u32,
    pub tokens: u64,
    /// Rounds one after another in which the Coordinator did nothing.
    pub idle: u32,
    /// It goes on once the user writes.
    pub held: bool,
    /// When the Coordinator ended its last turn.
    pub since: i64,
    /// The Coordinator has been told of it.
    pub known: bool,
    /// The user wrote after its present turn began, so how that one ends says nothing about what comes next.
    pub renewed: bool,
}

impl Goal {
    pub fn new(text: &str) -> Self { Self { text: text.into(), ..Self::default() } }

    pub fn is_spent(&self) -> bool { self.rounds >= GOAL_ROUNDS || self.tokens >= GOAL_TOKENS }

    /// The user is there: all limits count from now.
    pub fn renew(&mut self) { *self = Self { known: self.known, renewed: true, since: self.since, ..Self::new(&self.text) }; }

    /// A turn of the Coordinator begins with it.
    pub fn told(&mut self) { (self.known, self.renewed) = (true, false); }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Every {
    Ms(i64),
    /// At this minute of each day.
    Daily(u32),
}

/// A message or command that comes at its time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Timer {
    /// As the user wrote it.
    pub text: String,
    pub command: Command,
    pub at: i64,
    pub every: Option<Every>,
    /// When it was made. No two of a crew have the same, so it also is its number.
    pub made: i64,
}

impl Timer {
    /// `every 30m`, `daily 09:00`, `once`.
    pub fn rhythm(&self) -> String {
        match self.every {
            Some(Every::Ms(ms)) if ms % DAY == 0 => format!("every {}d", ms / DAY),
            Some(Every::Ms(ms)) if ms % (60 * MINUTE) == 0 => format!("every {}h", ms / (60 * MINUTE)),
            Some(Every::Ms(ms)) => format!("every {}m", ms / MINUTE),
            Some(Every::Daily(minute)) => format!("daily {:02}:{:02}", minute / 60, minute % 60),
            None => "once".into(),
        }
    }

    pub fn expired(&self, now: i64) -> bool {
        matches!(self.every, Some(Every::Ms(_))) && now.saturating_sub(self.made) >= LOOP_ENDS
    }

    /// The same one for its next time after `now`. None: that was the last.
    pub fn next(&self, now: i64) -> Option<Self> {
        let at = match self.every? {
            Every::Ms(ms) => now.checked_add(ms.max(MINUTE))?,
            Every::Daily(minute) => daily(minute, local(now)?)?,
        };
        (!self.expired(at)).then(|| Self { at, ..self.clone() })
    }
}

fn local(ms: i64) -> Option<DateTime<Local>> { DateTime::from_timestamp_millis(ms).map(|time| time.with_timezone(&Local)) }

/// The hour that a change of the clock leaves out has no time of its own: then the next one.
fn at_time(time: NaiveDateTime) -> Option<i64> {
    (0..3).find_map(|hours| Local.from_local_datetime(&(time + chrono::Duration::hours(hours))).earliest()).map(|time| time.timestamp_millis())
}

fn daily(minute: u32, now: DateTime<Local>) -> Option<i64> {
    let time = NaiveTime::from_hms_opt(minute / 60, minute % 60, 0)?;
    (0..3).filter_map(|days| at_time(now.date_naive().checked_add_days(Days::new(days))?.and_time(time))).find(|at| *at > now.timestamp_millis())
}

/// `30m`, `2h`, `1d`.
fn span(word: &str) -> Option<i64> {
    let (number, unit) = word.split_at_checked(word.len().checked_sub(1)?)?;
    let unit = match unit { "m" => MINUTE, "h" => 60 * MINUTE, "d" => DAY, _ => return None };
    number.parse::<u32>().ok().filter(|number| (1..=100_000).contains(number)).map(|number| i64::from(number) * unit)
}

fn clock(word: &str) -> Option<NaiveTime> { NaiveTime::parse_from_str(word, "%H:%M").ok() }

fn split(text: &str) -> (&str, &str) { text.split_once(char::is_whitespace).map_or((text, ""), |(word, rest)| (word, rest.trim_start())) }

/// The arguments of `/loop`: how often, and what.
pub fn parse_loop(args: &str) -> Result<(Every, &str)> {
    let (word, text) = split(args.trim());
    let every = span(word).with_context(|| format!("'{word}' is no interval: /loop 30m TEXT, with m, h or d"))?;
    ensure!(every < LOOP_ENDS, "a loop ends after 7 days, so its interval has to be shorter");
    ensure!(!text.is_empty(), "what is to be repeated? /loop {word} TEXT");
    Ok((Every::Ms(every), text))
}

/// The arguments of `/schedule`: when, whether each day, and what.
pub fn parse_schedule(args: &str, now: i64) -> Result<(i64, Option<Every>, &str)> {
    const HOW: &str = "/schedule 18:00 TEXT, also 2h, tomorrow 9:00, daily 9:00 or 2027-01-31 9:00";
    let now = local(now).context("the clock is wrong")?;
    let (word, rest) = split(args.trim());
    let (second, after) = split(rest);
    let minute = |time: NaiveTime| { use chrono::Timelike; time.hour() * 60 + time.minute() };
    let (at, every, text) = if let Some(span) = span(word) {
        (Some(now.timestamp_millis() + span), None, rest)
    } else if let Some(time) = clock(word) {
        (daily(minute(time), now), None, rest)
    } else {
        let time = clock(second).with_context(|| format!("'{word}' is no time: {HOW}"))?;
        match word {
            "daily" => (daily(minute(time), now), Some(Every::Daily(minute(time))), after),
            "tomorrow" => (now.date_naive().succ_opt().and_then(|day| at_time(day.and_time(time))), None, after),
            _ => {
                let day = NaiveDate::parse_from_str(word, "%Y-%m-%d").with_context(|| format!("'{word}' is no day: {HOW}"))?;
                (at_time(day.and_time(time)), None, after)
            }
        }
    };
    let at = at.context("there is no such time")?;
    if at <= now.timestamp_millis() { bail!("that time is over"); }
    ensure!(!text.is_empty(), "what is to be done then? {HOW}");
    Ok((at, every, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(text: &str) -> i64 { at_time(NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap()).unwrap() }

    #[test]
    fn intervals_and_times_are_read() {
        assert_eq!(parse_loop("30m  check the build").unwrap(), (Every::Ms(30 * MINUTE), "check the build"));
        assert_eq!(parse_loop("2h /review src").unwrap(), (Every::Ms(120 * MINUTE), "/review src"));
        for wrong in ["", "check it", "0m x", "30s x", "30m", "7d x", "99999999999m x", "č x"] { assert!(parse_loop(wrong).is_err(), "{wrong}"); }

        let now = ms("2026-12-26 12:00");
        for (args, at, every, text) in [
            ("2h look", "2026-12-26 14:00", None, "look"),
            ("18:00 look again", "2026-12-26 18:00", None, "look again"),
            ("9:30 look", "2026-12-27 09:30", None, "look"),
            ("12:00 look", "2026-12-27 12:00", None, "look"),
            ("tomorrow 18:00 look", "2026-12-27 18:00", None, "look"),
            ("daily 9:00 look", "2026-12-27 09:00", Some(Every::Daily(540)), "look"),
            ("2027-01-31 9:00 look", "2027-01-31 09:00", None, "look"),
        ] {
            assert_eq!(parse_schedule(args, now).unwrap(), (ms(at), every, text), "{args}");
        }
        for wrong in ["", "18:00", "daily look", "someday 9:00 x", "25:00 x", "2026-12-26 9:00 x", "tomorrow x"] { assert!(parse_schedule(wrong, now).is_err(), "{wrong}"); }
    }

    #[test]
    fn a_timer_knows_its_next_time() {
        let now = ms("2026-12-26 12:00");
        let timer = |every| Timer { text: "x".into(), command: Command::Message("x".into()), at: now, every, made: now };
        assert!(timer(None).next(now).is_none());
        let often = timer(Some(Every::Ms(90 * MINUTE)));
        assert_eq!((often.next(now + 5).unwrap().at, often.rhythm().as_str()), (now + 5 + 90 * MINUTE, "every 90m"));
        assert!(often.next(now + LOOP_ENDS).is_none());
        let daily = timer(Some(Every::Daily(12 * 60)));
        assert_eq!((daily.next(now).unwrap().at, daily.rhythm().as_str()), (ms("2026-12-27 12:00"), "daily 12:00"));
        assert_eq!(daily.next(ms("2027-02-01 13:00")).unwrap().at, ms("2027-02-02 12:00"));
    }
}
