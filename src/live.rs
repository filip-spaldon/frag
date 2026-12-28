//! Live quotas and model catalogs of the enabled agents, owned by the TUI (SPEC §14).
//!
//! Everything lives in memory. `tick` starts background fetches for the agents something on the
//! screen needs and takes in their results; the UI thread never waits.

use crate::config::{Config, Paths};
use crate::model::AgentKind;
use crate::usage::{self, LiveQuota};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
use std::path::{Component, Path};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

/// How old a catalog may get before it is fetched again, while something needs it.
const INTERVAL_MS: i64 = 60_000;
/// Longest wait after repeated failures.
const MAX_BACKOFF_MS: i64 = 15 * 60_000;
/// Time before a catalog expires without a renewal.
const EXPIRE_MS: i64 = 2 * INTERVAL_MS;
/// An agent is asked for its quota at most once in this time.
const QUOTA_INTERVAL_MS: i64 = 5 * 60_000;
/// Longest wait a `Retry-After` can ask for, and the life of a window without a reset time.
const QUOTA_MAX_MS: i64 = 30 * 60_000;
/// Where nobody is signed in no service is asked, and the user can sign in any time.
const SIGN_IN_MS: i64 = 60_000;

/// One model an agent offers now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelInfo {
    /// What a role spec stores and the driver sends (`opus`, `gpt-6.2-sol`).
    pub id: String,
    /// The concrete model behind `id`.
    pub resolved: String,
    pub name: String,
    pub description: String,
    /// The model the agent uses when none is chosen.
    pub default: bool,
    /// Efforts in the agent's order; empty when the model has no effort setting.
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
}

/// `opus-5.6` for `claude-opus-5-6`. The names of the other agents are short and whole already.
pub fn short_model(id: &str) -> String {
    let Some(name) = id.strip_prefix("claude-") else { return id.into() };
    let (name, more) = name.split_at(name.find('[').unwrap_or(name.len()));
    let mut parts: Vec<&str> = name.split('-').collect();
    let number = |part: &&str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if parts.len() > 1 { parts.pop_if(|part| number(&&**part) && part.len() == 8); }
    let words = parts.iter().rposition(|part| !number(part)).map_or(0, |at| at + 1);
    let version = parts.split_off(words).join(".");
    let name = parts.into_iter().chain(Some(version.as_str()).filter(|version| !version.is_empty())).collect::<Vec<_>>().join("-");
    name + more
}

/// The model and the effort of a role as they are shown: the model behind a short name or the default, always by
/// its own name, and in brackets the effort the agent takes when none is set.
pub fn shown_spec(catalog: &State<Vec<ModelInfo>>, model: &str, effort: &str) -> (String, String) {
    let models: &[ModelInfo] = if let State::Ready(models, _) = catalog { models } else { &[] };
    let found = models.iter().find(|known| if model.is_empty() { known.default } else { known.id == model });
    let name = match found {
        Some(known) => short_model(if known.resolved.is_empty() { &known.id } else { &known.resolved }),
        None if model.is_empty() => match catalog {
            State::Loading => "…",
            State::Ready(..) => "unknown",
            State::Unavailable(_) => "unavailable",
        }.into(),
        None => short_model(model),
    };
    let default = found.and_then(|known| known.default_effort.as_ref().filter(|effort| known.efforts.contains(effort)));
    let effort = match default {
        _ if !effort.is_empty() => effort.into(),
        Some(default) => format!("default ({default})"),
        None => "default".into(),
    };
    (name, effort)
}

#[derive(Clone, Debug, PartialEq)]
pub enum State<T> {
    Loading,
    /// The value and when it was received (epoch ms).
    Ready(T, i64),
    /// Why there is no value, in a few words.
    Unavailable(String),
}

/// One general quota window of an agent, ready to show.
#[derive(Debug, Default)]
pub struct QuotaError {
    pub reason: String,
    pub retry_after_secs: Option<i64>,
}

impl From<String> for QuotaError {
    fn from(reason: String) -> Self { Self { reason, retry_after_secs: None } }
}

impl From<&str> for QuotaError {
    fn from(reason: &str) -> Self { reason.to_owned().into() }
}

/// Where the values come from. Called on background threads only.
pub trait Fetch: Send + Sync {
    fn quota(&self, paths: &Paths, cfg: &Config, agent: AgentKind) -> Result<LiveQuota, QuotaError>;
    fn models(&self, paths: &Paths, cfg: &Config, agent: AgentKind) -> Result<Vec<ModelInfo>, String>;
}

/// Asks the agents themselves.
struct AgentFetch;

impl Fetch for AgentFetch {
    fn quota(&self, paths: &Paths, cfg: &Config, agent: AgentKind) -> Result<LiveQuota, QuotaError> {
        let quota = usage::fetch_live(paths, cfg, agent);
        match quota.status {
            Some(reason) => Err(QuotaError { reason, retry_after_secs: quota.retry_after_secs }),
            None => Ok(quota),
        }
    }

    fn models(&self, paths: &Paths, cfg: &Config, agent: AgentKind) -> Result<Vec<ModelInfo>, String> {
        crate::catalog::fetch(paths, cfg, agent)
            .map_err(|error| error.to_string().lines().next().unwrap_or_default().chars().take(60).collect())
    }
}

enum Event {
    Quota(AgentKind, Result<LiveQuota, QuotaError>),
    Models(AgentKind, Result<Vec<ModelInfo>, String>),
}

struct Slot<T> {
    state: State<T>,
    /// Not fetched again before this time (epoch ms; the wall clock also runs during suspend).
    next: i64,
    failures: u32,
    running: bool,
}

impl<T> Slot<T> {
    fn new(state: State<T>) -> Self { Self { state, next: 0, failures: 0, running: false } }

    fn due(&self, now: i64) -> bool {
        // A clock set back must not stop the refresh.
        !self.running && (now >= self.next || self.next - now > MAX_BACKOFF_MS)
    }

    fn finish(&mut self, result: Result<T, String>, now: i64) {
        self.running = false;
        match result {
            Ok(value) => {
                self.state = State::Ready(value, now);
                self.failures = 0;
                self.next = now + INTERVAL_MS;
            }
            Err(error) => {
                self.next = now + (INTERVAL_MS << self.failures.min(8)).min(MAX_BACKOFF_MS);
                self.failures += 1;
                self.state = State::Unavailable(error);
            }
        }
    }

    fn expire(&mut self, now: i64) {
        if let State::Ready(_, at) = self.state && !(0..=EXPIRE_MS).contains(&(now - at)) {
            self.state = State::Loading;
        }
    }
}

struct QuotaSlot {
    /// The last live value; its windows end at their own reset times.
    quota: Option<LiveQuota>,
    /// When the current value arrived.
    received: i64,
    /// Why the last request failed.
    error: Option<String>,
    /// When the last request ended.
    asked: i64,
    next: i64,
    /// The end of the agent's own `Retry-After`.
    hold: i64,
    failures: u32,
    running: bool,
}

impl QuotaSlot {
    fn new() -> Self {
        Self { quota: None, received: 0, error: None, asked: 0, next: 0, hold: 0, failures: 0, running: false }
    }

    fn due(&self, now: i64) -> bool {
        // A clock set back must not stop the refresh.
        !self.running && (now >= self.next || self.next - now > QUOTA_MAX_MS)
    }

    fn current(&self, window: &usage::QuotaWindow, now: i64) -> bool {
        now < window.resets_at_ms.unwrap_or(self.received + QUOTA_MAX_MS)
    }

    /// Why a window has no value, or `None` while the agent is about to be asked.
    fn reason(&self, now: i64) -> Option<String> {
        self.error.clone().or_else(|| (now < self.next).then(|| "the window was reset".into()))
    }

    fn finish(&mut self, result: Result<LiveQuota, QuotaError>, now: i64) {
        self.running = false;
        (self.asked, self.hold) = (now, 0);
        match result {
            Ok(quota) => {
                self.received = now;
                self.quota = Some(quota);
                self.error = None;
                self.failures = 0;
                self.next = now + QUOTA_INTERVAL_MS;
            }
            Err(error) => {
                self.failures += 1;
                self.next = now + match error.retry_after_secs {
                    Some(seconds) => seconds.saturating_mul(1000).clamp(QUOTA_INTERVAL_MS, QUOTA_MAX_MS),
                    None if error.reason.starts_with("not signed in") => SIGN_IN_MS,
                    None => QUOTA_INTERVAL_MS * i64::from(self.failures.min(3)),
                };
                if error.retry_after_secs.is_some() { self.hold = self.next; }
                self.error = Some(error.reason);
            }
        }
    }
}

/// Removes an obsolete frag file relative to an open directory without traversing symlinks.
fn remove_old_cache(directory: &Path, file: &CStr) -> std::io::Result<()> {
    let dir_flags = libc::O_DIRECTORY | libc::O_NOFOLLOW;
    let base = if directory.is_absolute() { "/" } else { "." };
    let mut dir: OwnedFd = OpenOptions::new().read(true).custom_flags(dir_flags).open(base)?.into();
    for component in directory.components() {
        let Component::Normal(name) = component else {
            if component == Component::ParentDir { return Err(std::io::ErrorKind::InvalidInput.into()); }
            continue;
        };
        let name = CString::new(name.as_bytes())?;
        // SAFETY: dir is open and name is one NUL-terminated path component.
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), dir_flags | libc::O_CLOEXEC) };
        if fd == -1 { return Err(std::io::Error::last_os_error()); }
        // SAFETY: openat returned a new descriptor owned by this function.
        dir = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    // SAFETY: dir is open and file is a NUL-terminated filename. unlinkat unlinks symlinks directly.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), file.as_ptr(), 0) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The agents whose values are on the screen.
#[derive(Default)]
pub struct Need {
    pub quota: Vec<AgentKind>,
    pub models: Vec<AgentKind>,
}

pub struct Live {
    fetch: Option<Arc<dyn Fetch>>,
    quotas: BTreeMap<AgentKind, QuotaSlot>,
    models: BTreeMap<AgentKind, Slot<Vec<ModelInfo>>>,
    /// The next tick asks every enabled agent for its quota once.
    starting: bool,
    now: i64,
    tx: Sender<Event>,
    rx: Receiver<Event>,
}

impl Live {
    fn build(fetch: Option<Arc<dyn Fetch>>) -> Self {
        fn slots<T>(off: bool) -> BTreeMap<AgentKind, Slot<T>> {
            AgentKind::ALL.into_iter().map(|agent| (agent, Slot::new(
                if off { State::Unavailable("live data is off".into()) } else { State::Loading }))).collect()
        }
        let (tx, rx) = mpsc::channel();
        let off = fetch.is_none();
        let quotas = AgentKind::ALL.into_iter().map(|agent| (agent, QuotaSlot::new())).collect();
        Self { fetch, quotas, models: slots(off), starting: false, now: 0, tx, rx }
    }

    /// Fetches nothing. The default of an `App`, so a test never starts an agent.
    pub fn off() -> Self { Self::build(None) }

    #[cfg(test)]
    pub fn with(fetch: Arc<dyn Fetch>) -> Self { Self::build(Some(fetch)) }

    /// The service of a running TUI.
    pub fn start(paths: &Paths) -> Self {
        // frag's own cache file of earlier versions; nothing reads it now.
        let _ = remove_old_cache(&paths.data_dir, c"usage-cache.json");
        Self { starting: true, ..Self::build(Some(Arc::new(AgentFetch))) }
    }

    /// The windows that still hold, with the reason for a missing or old one in `status`.
    pub fn quota(&self, agent: AgentKind) -> State<LiveQuota> {
        if self.fetch.is_none() { return State::Unavailable("live data is off".into()); }
        let slot = &self.quotas[&agent];
        let reason = slot.reason(self.now);
        let Some(quota) = &slot.quota else { return slot.error.clone().map_or(State::Loading, State::Unavailable) };
        let mut current = quota.clone();
        current.limits.retain(|window| slot.current(window, self.now));
        if current.limits.len() < quota.limits.len() {
            if current.limits.is_empty() { return reason.map_or(State::Loading, State::Unavailable); }
            current.status = reason;
        } else {
            current.status = slot.error.clone();
        }
        State::Ready(current, quota.fetched_at_ms)
    }

    /// Whether the agent said that nobody is signed in to it.
    pub fn signed_out(&self, agent: AgentKind) -> bool { self.quotas[&agent].error.as_deref().is_some_and(usage::signed_out) }

    /// How old the value of a window is: `now`, `40s`, `4m`.
    pub fn window_age(&self, agent: AgentKind) -> String {
        usage::format_age(self.now - self.quotas[&agent].received)
    }

    /// The models `agent` offers now. Fetched while a dialog or tab that shows models is open.
    pub fn models(&self, agent: AgentKind) -> &State<Vec<ModelInfo>> { &self.models[&agent].state }

    /// Forgets the failed answers about models, so that a tick that needs them asks again.
    pub fn retry_models(&mut self) { self.retry_models_of(&AgentKind::ALL); }

    pub fn retry_models_of(&mut self, agents: &[AgentKind]) {
        if self.fetch.is_none() { return; }
        for (_, slot) in self.models.iter_mut().filter(|(agent, slot)| agents.contains(agent) && !slot.running && matches!(slot.state, State::Unavailable(_))) {
            *slot = Slot::new(State::Loading);
        }
    }

    /// A quota fetch of one of `agents` is running.
    pub fn refreshing(&self, agents: &[AgentKind]) -> bool { agents.iter().any(|agent| self.quotas[agent].running) }

    /// Ends frag's own back-off, never the 5 minutes between requests or the agent's
    /// `Retry-After`. Returns whether one of `agents` is asked at the next tick.
    pub fn hurry_quota(&mut self, agents: &[AgentKind]) -> bool {
        let mut due = false;
        for agent in agents {
            let slot = self.quotas.get_mut(agent).unwrap();
            slot.next = slot.next.min((slot.asked + QUOTA_INTERVAL_MS).max(slot.hold));
            due |= slot.due(self.now);
        }
        due
    }

    /// Takes in finished fetches and starts the fetches that are due.
    pub fn tick(&mut self, paths: &Paths, cfg: &Config, need: &Need, now: i64) {
        let Some(fetch) = self.fetch.clone() else { return };
        self.now = now;
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Quota(agent, result) => self.quotas.get_mut(&agent).unwrap().finish(result, now),
                Event::Models(agent, result) => self.models.get_mut(&agent).unwrap().finish(result, now),
            }
        }
        for slot in self.models.values_mut() { slot.expire(now); }
        let first = if std::mem::take(&mut self.starting) { cfg.enabled_agents() } else { Vec::new() };
        for &agent in first.iter().chain(&need.quota) {
            let slot = self.quotas.get_mut(&agent).unwrap();
            if !slot.due(now) { continue; }
            slot.running = true;
            spawn(&fetch, &self.tx, paths, cfg, move |fetch, paths, cfg| Event::Quota(agent, guard(|| fetch.quota(paths, cfg, agent))));
        }
        for &agent in &need.models {
            let slot = self.models.get_mut(&agent).unwrap();
            if !slot.due(now) { continue; }
            slot.running = true;
            spawn(&fetch, &self.tx, paths, cfg, move |fetch, paths, cfg| Event::Models(agent, guard(|| fetch.models(paths, cfg, agent))));
        }
    }
}

/// A panic in a fetch is a failed fetch: the slot must not stay busy for ever.
fn guard<T, E: From<&'static str>>(fetch: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    catch_unwind(AssertUnwindSafe(fetch)).unwrap_or_else(|_| Err("fetch failed".into()))
}

fn spawn(fetch: &Arc<dyn Fetch>, tx: &Sender<Event>, paths: &Paths, cfg: &Config,
    run: impl FnOnce(&dyn Fetch, &Paths, &Config) -> Event + Send + 'static) {
    let (fetch, tx, paths, cfg) = (Arc::clone(fetch), tx.clone(), paths.clone(), cfg.clone());
    std::thread::spawn(move || { let _ = tx.send(run(fetch.as_ref(), &paths, &cfg)); });
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Answers from a script the test changes while the service runs.
    #[derive(Default)]
    pub struct Fake {
        pub quota: Mutex<BTreeMap<AgentKind, Result<f64, String>>>,
        pub retry_after_secs: Mutex<Option<i64>>,
        /// The reset times of the 5h and the 7d window.
        pub resets_at_ms: Mutex<[Option<i64>; 2]>,
        pub weekly: Mutex<BTreeMap<AgentKind, f64>>,
        pub models: Mutex<Option<String>>,
        pub catalogs: Mutex<BTreeMap<AgentKind, Vec<ModelInfo>>>,
        pub calls: Mutex<Vec<(&'static str, AgentKind)>>,
        /// Fetches wait while this is held.
        pub gate: Mutex<()>,
    }

    impl Fake {
        pub fn set(&self, agent: AgentKind, value: Result<f64, &str>) {
            self.quota.lock().unwrap().insert(agent, value.map_err(str::to_owned));
        }
        fn count(&self, kind: &str) -> usize { self.calls.lock().unwrap().iter().filter(|(k, _)| *k == kind).count() }
    }

    impl Fetch for Fake {
        fn quota(&self, _: &Paths, _: &Config, agent: AgentKind) -> Result<LiveQuota, QuotaError> {
            self.calls.lock().unwrap().push(("quota", agent));
            drop(self.gate.lock().unwrap());
            let percent = self.quota.lock().unwrap().get(&agent).cloned().unwrap_or(Ok(0.5))
                .map_err(|reason| QuotaError { reason, retry_after_secs: *self.retry_after_secs.lock().unwrap() })?;
            let weekly = self.weekly.lock().unwrap().get(&agent).copied().unwrap_or(0.1);
            let [five, seven] = *self.resets_at_ms.lock().unwrap();
            Ok(LiveQuota { limits: vec![
                usage::QuotaWindow { resets_at_ms: five, ..window("Session (5h)", percent) },
                usage::QuotaWindow { resets_at_ms: seven, ..window("Weekly (7d)", weekly) },
            ], ..Default::default() })
        }
        fn models(&self, _: &Paths, _: &Config, agent: AgentKind) -> Result<Vec<ModelInfo>, String> {
            self.calls.lock().unwrap().push(("models", agent));
            drop(self.gate.lock().unwrap());
            match self.models.lock().unwrap().clone() {
                Some(error) => Err(error),
                None => Ok(self.catalogs.lock().unwrap().get(&agent).cloned().unwrap_or_else(||
                    vec![ModelInfo { id: format!("{agent}-model"), name: format!("{} Model", agent.name()), efforts: vec!["high".into()], ..Default::default() }])),
            }
        }
    }

    fn window(label: &str, percent: f64) -> usage::QuotaWindow {
        usage::QuotaWindow { label: label.into(), percent, resets_at_ms: None }
    }

    struct Fx { live: Live, fake: Arc<Fake>, paths: Paths, cfg: Config, dir: tempfile::TempDir }

    impl Fx {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let fake = Arc::new(Fake::default());
            Self { live: Live::with(fake.clone()), fake, paths: Paths::with_home(dir.path()), cfg: Config::default(), dir }
        }
        fn tick(&mut self, quota: &[AgentKind], models: &[AgentKind], now: i64) {
            let need = Need { quota: quota.into(), models: models.into() };
            self.live.tick(&self.paths, &self.cfg, &need, now);
        }
        /// Ticks, then takes in what the started fetches return, all at the same time.
        fn settle(&mut self, quota: &[AgentKind], models: &[AgentKind], now: i64) {
            self.tick(quota, models, now);
            let end = Instant::now() + Duration::from_secs(5);
            while self.live.quotas.values().any(|s| s.running) || self.live.models.values().any(|s| s.running) {
                assert!(Instant::now() < end, "a fetch did not end");
                std::thread::sleep(Duration::from_millis(1));
                self.tick(&[], models, now);
            }
        }
        /// `50%/10% now`: the windows with the age of the first, or why there is none.
        fn text(&self, agent: AgentKind) -> String {
            match self.live.quota(agent) {
                State::Loading => "…".into(),
                State::Unavailable(reason) => format!("unavailable: {reason}"),
                State::Ready(quota, _) => {
                    let used = quota.limits.iter().map(|window| format!("{:.0}%", window.percent * 100.0))
                        .collect::<Vec<_>>().join("/");
                    format!("{used} {}", self.live.window_age(agent))
                }
            }
        }
    }

    const C: AgentKind = AgentKind::Claude;
    const T0: i64 = 1_800_000_000_000;

    const FIVE: i64 = QUOTA_INTERVAL_MS;

    #[test]
    fn only_viewed_agents_are_polled_and_only_when_due() {
        let mut fx = Fx::new();
        for i in 0..5 { fx.settle(&[], &[], T0 + i * FIVE); }
        assert_eq!(fx.fake.count("quota"), 0);
        assert_eq!(fx.text(C), "…");
        fx.settle(&[C], &[], T0);
        assert_eq!(*fx.fake.calls.lock().unwrap(), [("quota", C)]);
        assert_eq!((fx.text(C).as_str(), fx.text(AgentKind::Codex).as_str()), ("50%/10% now", "…"));
        // The age is always there, and a closed and opened screen does not ask earlier.
        for (after, age) in [(40_000, "40s"), (FIVE - 1, "4m")] {
            fx.settle(&[], &[], T0 + after);
            fx.settle(&[C], &[], T0 + after);
            assert_eq!((fx.fake.count("quota"), fx.text(C)), (1, format!("50%/10% {age}")));
        }
        fx.fake.set(C, Ok(0.61));
        fx.settle(&[C], &[], T0 + FIVE);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (2, "61%/10% now"));
        // Nobody looked for hours and the reset times are unknown: the old number is gone.
        fx.tick(&[], &[], T0 + 100 * FIVE);
        assert_eq!(fx.text(C), "…");
        assert_eq!(std::fs::read_dir(fx.dir.path()).unwrap().count(), 0, "nothing is written");
    }

    #[test]
    fn the_start_asks_every_enabled_agent_once() {
        let mut fx = Fx::new();
        fx.live.starting = true;
        for i in 0..5 { fx.settle(&[], &[], T0 + i * FIVE); }
        let asked = fx.fake.calls.lock().unwrap().iter().map(|(_, agent)| *agent).collect::<std::collections::BTreeSet<_>>();
        assert_eq!((fx.fake.count("quota"), asked.into_iter().collect::<Vec<_>>()), (fx.cfg.enabled_agents().len(), fx.cfg.enabled_agents()));
    }

    #[test]
    fn one_fetch_per_agent_is_in_flight() {
        let mut fx = Fx::new();
        let fake = fx.fake.clone();
        let gate = fake.gate.lock().unwrap();
        for i in 0..5 {
            fx.live.hurry_quota(&[C]);
            fx.tick(&[C], &[], T0 + i * FIVE);
        }
        assert!(fx.live.refreshing(&[C]) && !fx.live.refreshing(&[AgentKind::Codex]));
        drop(gate);
        fx.settle(&[], &[], T0 + 5 * FIVE);
        assert_eq!(fake.count("quota"), 1);
    }

    #[test]
    fn quota_failures_keep_the_value_until_its_reset_and_back_off() {
        let mut fx = Fx::new();
        *fx.fake.resets_at_ms.lock().unwrap() = [Some(T0 + 4 * FIVE), Some(T0 + 1000 * FIVE)];
        fx.settle(&[C], &[], T0);
        fx.fake.set(C, Err("rate limited (429)"));
        // Without `Retry-After`: 5, then 10, then 15 minutes.
        for (at, calls, text) in [(1, 2, "50%/10% 5m"), (2, 3, "50%/10% 10m"), (3, 3, "50%/10% 15m"),
            (4, 4, "10% 20m"), (6, 4, "10% 30m"), (7, 5, "10% 35m")] {
            fx.settle(&[C], &[], T0 + at * FIVE);
            assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (calls, text), "{at}");
        }
        assert!(matches!(fx.live.quota(C), State::Ready(quota, _) if quota.limits.len() == 1
            && quota.status.as_deref() == Some("rate limited (429)")));
        // `r` ends the back-off, but not the 5 minutes between two requests.
        fx.settle(&[C], &[], T0 + 8 * FIVE - 1);
        assert!(!fx.live.hurry_quota(&[C]));
        fx.tick(&[], &[], T0 + 8 * FIVE);
        assert!(fx.live.hurry_quota(&[C]));
        *fx.fake.resets_at_ms.lock().unwrap() = [None; 2];
        fx.fake.set(C, Ok(0.2));
        fx.settle(&[C], &[], T0 + 8 * FIVE);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (6, "20%/10% now"));
        // A clock set back does not stop the refresh.
        fx.settle(&[C], &[], T0 - 100 * FIVE);
        assert_eq!(fx.fake.count("quota"), 7);
        // A first fetch that fails has nothing to keep.
        fx.fake.set(AgentKind::Codex, Err("not signed in"));
        fx.settle(&[AgentKind::Codex], &[], T0);
        assert_eq!(fx.text(AgentKind::Codex), "unavailable: not signed in");
    }

    #[test]
    fn retry_after_is_honored_up_to_thirty_minutes() {
        for (seconds, wait) in [(1, FIVE), (12 * 60, 12 * 60_000), (100_000, 30 * 60_000), (i64::MAX, 30 * 60_000)] {
            let mut fx = Fx::new();
            fx.fake.set(C, Err("rate limited (429)"));
            *fx.fake.retry_after_secs.lock().unwrap() = Some(seconds);
            fx.settle(&[C], &[], T0);
            fx.settle(&[C], &[], T0 + wait - 1);
            assert_eq!((fx.live.hurry_quota(&[C]), fx.fake.count("quota")), (false, 1), "{seconds}");
            fx.settle(&[C], &[], T0 + wait);
            assert_eq!(fx.fake.count("quota"), 2, "{seconds}");
        }
    }

    #[test]
    fn viewed_catalogs_refresh_every_minute_and_hide_failures_immediately() {
        let mut fx = Fx::new();
        assert_eq!(*fx.live.models(C), State::Loading);
        fx.settle(&[], &[C], T0);
        assert!(matches!(fx.live.models(C), State::Ready(list, _) if list[0].id == "claude-model"));
        fx.fake.catalogs.lock().unwrap().insert(C, vec![ModelInfo { id: "replacement".into(), ..Default::default() }]);
        fx.settle(&[], &[C], T0 + INTERVAL_MS - 1);
        assert_eq!(fx.fake.count("models"), 1);
        fx.settle(&[], &[C], T0 + INTERVAL_MS);
        assert_eq!(fx.fake.count("models"), 2);
        assert!(matches!(fx.live.models(C), State::Ready(list, _) if list[0].id == "replacement"));

        *fx.fake.models.lock().unwrap() = Some("timed out".into());
        fx.settle(&[], &[C], T0 + 2 * INTERVAL_MS);
        assert_eq!(*fx.live.models(C), State::Unavailable("timed out".into()));
        *fx.fake.models.lock().unwrap() = None;
        fx.settle(&[], &[C], T0 + 3 * INTERVAL_MS - 1);
        assert_eq!(*fx.live.models(C), State::Unavailable("timed out".into()));
        fx.settle(&[], &[C], T0 + 3 * INTERVAL_MS);
        assert!(matches!(fx.live.models(C), State::Ready(list, _) if list[0].id == "replacement"));
        assert_eq!(fx.fake.count("quota"), 0);
    }

    #[test]
    fn a_reset_hides_only_the_ended_window_and_does_not_poll_early() {
        let mut fx = Fx::new();
        *fx.fake.resets_at_ms.lock().unwrap() = [Some(T0 + 10_000), None];
        fx.settle(&[C], &[], T0);
        fx.tick(&[C], &[], T0 + 9_999);
        assert_eq!(fx.text(C), "50%/10% now");
        fx.tick(&[C], &[], T0 + 10_000);
        assert_eq!(fx.text(C), "10% 10s");
        assert!(matches!(fx.live.quota(C), State::Ready(quota, _) if quota.limits == [window("Weekly (7d)", 0.1)]));
        assert!(!fx.live.refreshing(&[C]));
        *fx.fake.resets_at_ms.lock().unwrap() = [None; 2];
        fx.settle(&[C], &[], T0 + FIVE);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (2, "50%/10% now"));
    }

    #[test]
    fn obsolete_cache_cleanup_never_traverses_symlinks() {
        use std::{fs, os::unix::fs::symlink};
        let fx = Fx::new();
        // Canonicalize the temporary root to handle platforms with a symlinked temp directory.
        let root = fx.dir.path().canonicalize().unwrap();
        let native = root.join("native");
        let frag = root.join("frag");
        fs::create_dir(&native).unwrap();
        fs::create_dir(&frag).unwrap();
        fs::write(native.join("frag-models.tsv"), "keep").unwrap();
        symlink(&native, frag.join("cache")).unwrap();
        assert!(remove_old_cache(&frag.join("cache"), c"frag-models.tsv").is_err());
        assert_eq!(fs::read_to_string(native.join("frag-models.tsv")).unwrap(), "keep");

        let local = frag.join("local-cache");
        fs::create_dir(&local).unwrap();
        symlink(native.join("frag-models.tsv"), local.join("frag-models.tsv")).unwrap();
        remove_old_cache(&local, c"frag-models.tsv").unwrap();
        assert!(local.join("frag-models.tsv").symlink_metadata().is_err());
        assert!(native.join("frag-models.tsv").is_file());
    }

    #[test]
    fn off_fetches_nothing() {
        let mut fx = Fx::new();
        fx.live = Live::off();
        fx.settle(&[C], &[C], T0);
        assert!(!fx.live.refreshing(&AgentKind::ALL));
        assert!(matches!(fx.live.quota(C), State::Unavailable(_)));
    }
}
