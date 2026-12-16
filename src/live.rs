//! Live quotas and model catalogs of the enabled agents, owned by the TUI (SPEC §14).
//!
//! Everything lives in memory. `tick` starts background fetches for the agents something on the
//! screen (or a hosted crew) needs and takes in their results; the UI thread never waits.

use crate::config::{Config, Paths};
use crate::model::{AgentKind, now_ms};
use crate::usage::{self, LiveQuota};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
use std::path::{Component, Path};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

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

#[derive(Clone, Debug, PartialEq)]
pub enum State<T> {
    Loading,
    /// The value and when it was received (epoch ms).
    Ready(T, i64),
    /// Why there is no value, in a few words.
    Unavailable(String),
}

/// One general quota window of an agent, ready to show.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    /// `5h`, `7d`.
    pub label: String,
    /// The fraction used, or why there is no value.
    pub used: Result<f64, String>,
    /// `2h10m`, `Tue`; empty when unknown.
    pub reset: String,
    pub age_ms: i64,
}

/// A failed quota request.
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
        crate::crew::driver::catalog::fetch(paths, cfg, agent)
            .map_err(|error| error.to_string().lines().next().unwrap_or_default().chars().take(60).collect())
    }
}

/// MOCK values for UI checks (`FRAG_CREW_MOCK_SCRIPT`); no agent or network is used. The optional
/// JSON file in `FRAG_LIVE_MOCK` is read on every fetch: `{"claude": 41, "codex": "reason"}` gives
/// a 5h percentage or a failure per agent; the 7d window is always 66 %.
struct MockFetch;

impl Fetch for MockFetch {
    fn quota(&self, _: &Paths, _: &Config, agent: AgentKind) -> Result<LiveQuota, QuotaError> {
        let file = std::env::var_os("FRAG_LIVE_MOCK").and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()).unwrap_or_default();
        let value = &file[agent.as_str()];
        if let Some(reason) = value.as_str() { return Err(reason.into()); }
        let percent = value.as_f64().unwrap_or([33.0, 12.0, 5.0][agent.index()]) / 100.0;
        let window = |label: &str, percent, minutes: i64| usage::QuotaWindow {
            label: label.into(), percent, resets_at_ms: Some(now_ms() + minutes * 60_000),
        };
        Ok(LiveQuota {
            source: "mock".into(), fetched_at_ms: now_ms(),
            limits: vec![window("Session (5h)", percent, 130), window("Weekly (7d)", 0.66, 3 * 24 * 60)],
            ..LiveQuota::default()
        })
    }

    fn models(&self, _: &Paths, _: &Config, agent: AgentKind) -> Result<Vec<ModelInfo>, String> {
        let ids = match agent {
            AgentKind::Claude => &["haiku", "sonnet", "opus"][..],
            _ => &["mock-a", "mock-b"][..],
        };
        Ok(ids.iter().enumerate().map(|(i, &id)| ModelInfo {
            id: id.into(), resolved: format!("mock-{agent}-{id}-1"), name: format!("Mock {id}"),
            description: "Mock model".into(), default: i == 0,
            efforts: ["low", "medium", "high"].map(str::to_owned).into(), default_effort: Some("medium".into()),
        }).collect())
    }
}

enum Event {
    Quota(AgentKind, Result<LiveQuota, QuotaError>),
    Models(AgentKind, Result<Vec<ModelInfo>, String>),
    /// Windows a running role reported.
    Pushed(AgentKind, Vec<usage::QuotaWindow>),
}

/// The running TUI's service. Unset in tests, in the CLI and with mock data, where pushes are dropped.
static PUSH: Mutex<Option<Sender<Event>>> = Mutex::new(None);

/// Takes a quota frame a running role got from its agent (called by the drivers).
pub fn push(agent: AgentKind, frame: &Value) {
    let sink = PUSH.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(tx) = sink.as_ref() {
        let windows = usage::pushed_windows(agent, frame);
        if !windows.is_empty() { let _ = tx.send(Event::Pushed(agent, windows)); }
    }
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
    /// When each window was received: polls and pushes renew different windows.
    at: BTreeMap<String, i64>,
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
        Self { quota: None, at: BTreeMap::new(), error: None, asked: 0, next: 0, hold: 0, failures: 0, running: false }
    }

    fn due(&self, now: i64) -> bool {
        // A clock set back must not stop the refresh.
        !self.running && (now >= self.next || self.next - now > QUOTA_MAX_MS)
    }

    fn received(&self, window: &usage::QuotaWindow) -> i64 { self.at.get(&window.label).copied().unwrap_or(self.asked) }

    fn current(&self, window: &usage::QuotaWindow, now: i64) -> bool {
        now < window.resets_at_ms.unwrap_or(self.received(window) + QUOTA_MAX_MS)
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
                self.at = quota.limits.iter().chain(&quota.unused_weekly).map(|window| (window.label.clone(), now)).collect();
                self.quota = Some(quota);
                self.error = None;
                self.failures = 0;
                self.next = now + QUOTA_INTERVAL_MS;
            }
            Err(error) => {
                self.failures += 1;
                self.next = now + match error.retry_after_secs {
                    Some(seconds) => seconds.saturating_mul(1000).clamp(QUOTA_INTERVAL_MS, QUOTA_MAX_MS),
                    None => QUOTA_INTERVAL_MS * i64::from(self.failures.min(3)),
                };
                if error.retry_after_secs.is_some() { self.hold = self.next; }
                self.error = Some(error.reason);
            }
        }
    }

    fn push(&mut self, windows: Vec<usage::QuotaWindow>, now: i64) {
        let quota = self.quota.get_or_insert_with(|| LiveQuota { source: "running role".into(), ..LiveQuota::default() });
        for window in windows {
            self.at.insert(window.label.clone(), now);
            match quota.limits.iter_mut().find(|old| old.label == window.label) {
                Some(old) => *old = window,
                None => quota.limits.push(window),
            }
        }
        quota.fetched_at_ms = now;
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

/// The agents whose values are on the screen or used by a running crew.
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

    /// The service of a running TUI: mock values in mock fixture mode, else the real agents.
    pub fn start(paths: &Paths) -> Self {
        if std::env::var_os("FRAG_CREW_MOCK_SCRIPT").is_some() {
            return Self { starting: true, ..Self::build(Some(Arc::new(MockFetch))) };
        }
        // frag's own files of earlier versions; nothing reads them now.
        let _ = remove_old_cache(&paths.data_dir, c"usage-cache.json");
        let _ = remove_old_cache(&paths.agy_root().join("antigravity-cli/cache"), c"frag-models.tsv");
        let live = Self { starting: true, ..Self::build(Some(Arc::new(AgentFetch))) };
        *PUSH.lock().unwrap_or_else(|e| e.into_inner()) = Some(live.tx.clone());
        live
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

    /// How old the value of a window is: `now`, `40s`, `4m`.
    pub fn window_age(&self, agent: AgentKind, window: &usage::QuotaWindow) -> String {
        usage::format_age(self.now - self.quotas[&agent].received(window))
    }

    /// The models `agent` offers now. Fetched while a dialog or tab that shows models is open.
    pub fn models(&self, agent: AgentKind) -> &State<Vec<ModelInfo>> { &self.models[&agent].state }

    /// A quota fetch of one of `agents` is running.
    pub fn refreshing(&self, agents: &[AgentKind]) -> bool { agents.iter().any(|agent| self.quotas[agent].running) }

    /// The general windows of each enabled agent, at most the two fullest. Model-family windows
    /// do not describe the agent as a whole, except Agy's third-party (Claude/GPT) ones. Empty when the service is off.
    pub fn quotas(&self, cfg: &Config) -> Vec<(AgentKind, State<Vec<Window>>)> {
        if self.fetch.is_none() { return Vec::new(); }
        cfg.enabled_agents().into_iter().map(|agent| (agent, self.windows(agent))).collect()
    }

    fn windows(&self, agent: AgentKind) -> State<Vec<Window>> {
        let at = match self.quota(agent) {
            State::Ready(_, at) => at,
            State::Loading => return State::Loading,
            State::Unavailable(reason) => return State::Unavailable(reason),
        };
        let windows = self.display_windows(agent, self.quotas[&agent].quota.iter().flat_map(|q| &q.limits));
        // Agy bills its own models and the third-party ones apart: the fullest own window and
        // both third-party ones. Every other agent: its two fullest windows.
        let (mut windows, mut third) = windows.into_iter().partition::<Vec<_>, _>(|window| !window.label.starts_with(THIRD_PARTY));
        keep_fullest(&mut windows, if agent == AgentKind::Agy && !third.is_empty() { 1 } else { 2 });
        keep_fullest(&mut third, 2);
        windows.append(&mut third);
        State::Ready(windows, at)
    }

    fn display_windows<'a>(&self, agent: AgentKind, limits: impl Iterator<Item = &'a usage::QuotaWindow>) -> Vec<Window> {
        let slot = &self.quotas[&agent];
        let reason = slot.reason(self.now).unwrap_or_else(|| "asking again".into());
        limits.filter_map(|window| {
            let live = slot.current(window, self.now);
            Some(Window {
                label: general_window_label(&window.label).map(str::to_owned)
                    .or_else(|| (agent == AgentKind::Agy).then(|| third_party_label(&window.label)).flatten())?,
                used: if live { Ok(window.percent) } else { Err(reason.clone()) },
                reset: if live { usage::format_reset(window.resets_at_ms, self.now, true) } else { String::new() },
                age_ms: self.now - slot.received(window),
            })
        }).collect()
    }

    /// The Crew sidebar reserves all three slots even before the first successful poll.
    pub fn crew_agy(&self) -> State<Vec<Window>> {
        let slot = &self.quotas[&AgentKind::Agy];
        let limits = slot.quota.iter().flat_map(|q| q.limits.iter().chain(&q.unused_weekly));
        let windows = self.display_windows(AgentKind::Agy, limits);
        let slots = ["5h", "7d", "3P 7d"].map(|label| {
            let mut matches = windows.iter().filter(|w| w.label == label);
            matches.clone().find(|w| w.used.is_ok()).or_else(|| matches.next()).cloned()
                .unwrap_or_else(|| Window {
                    label: label.into(), used: Err(slot.error.clone().unwrap_or_else(|| "not reported".into())),
                    reset: String::new(), age_ms: 0,
                })
        });
        State::Ready(slots.into(), slot.asked)
    }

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

    /// Retries a catalog on the next tick, skipping the failure backoff.
    pub fn retry_models(&mut self, agent: AgentKind) {
        if self.fetch.is_none() { return; }
        let slot = self.models.get_mut(&agent).unwrap();
        if matches!(slot.state, State::Unavailable(_)) {
            slot.state = State::Loading;
            slot.next = 0;
        }
    }

    /// Takes in finished fetches and pushed quotas, then starts the fetches that are due.
    pub fn tick(&mut self, paths: &Paths, cfg: &Config, need: &Need, now: i64) {
        let Some(fetch) = self.fetch.clone() else { return };
        self.now = now;
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Quota(agent, result) => self.quotas.get_mut(&agent).unwrap().finish(result, now),
                Event::Models(agent, result) => self.models.get_mut(&agent).unwrap().finish(result, now),
                Event::Pushed(agent, windows) => self.quotas.get_mut(&agent).unwrap().push(windows, now),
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

// usage.rs prefixes family-specific windows. Only its unprefixed labels can
// describe a limit for the agent as a whole.
/// Agy's windows for the models that are not its own, as the crew screens name them (`3P 7d`).
const THIRD_PARTY: &str = "3P ";

fn third_party_label(label: &str) -> Option<String> {
    let span = label.rsplit(' ').next().filter(|span| matches!(*span, "5h" | "7d"))?;
    Some(format!("{THIRD_PARTY}{span}"))
}

fn keep_fullest(windows: &mut Vec<Window>, count: usize) {
    while windows.len() > count {
        let used = |window: &Window| *window.used.as_ref().unwrap_or(&-1.0);
        let least = (0..windows.len()).min_by(|&a, &b| used(&windows[a]).total_cmp(&used(&windows[b]))).unwrap_or(0);
        windows.remove(least);
    }
}

fn general_window_label(label: &str) -> Option<&str> {
    match label {
        "Session (5h)" => Some("5h"),
        "Weekly (7d)" => Some("7d"),
        "Limit" => Some("limit"),
        _ => {
            let duration = label.strip_suffix(" window")?;
            let digits = duration.strip_suffix(['h', 'm'])?;
            digits.parse::<u64>().ok().filter(|&value| value > 0).map(|_| duration)
        }
    }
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
            match self.live.quotas(&self.cfg).into_iter().find(|(a, _)| *a == agent).unwrap().1 {
                State::Loading => "…".into(),
                State::Unavailable(reason) => format!("unavailable: {reason}"),
                State::Ready(windows, _) => {
                    let used = windows.iter().map(|window| match &window.used {
                        Ok(used) => format!("{:.0}%", used * 100.0),
                        Err(reason) => reason.clone(),
                    }).collect::<Vec<_>>().join("/");
                    format!("{used} {}", usage::format_age(windows[0].age_ms))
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
            (4, 4, "rate limited (429)/10% 20m"), (6, 4, "rate limited (429)/10% 30m"), (7, 5, "rate limited (429)/10% 35m")] {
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
        fx.live.retry_models(C);
        fx.settle(&[], &[C], T0 + 2 * INTERVAL_MS + 1);
        assert!(matches!(fx.live.models(C), State::Ready(list, _) if list[0].id == "replacement"));
        assert_eq!(fx.fake.count("quota"), 0);
    }

    #[test]
    fn quotas_show_the_two_fullest_general_windows() {
        let mut fx = Fx::new();
        let codex = AgentKind::Codex;
        let five = window("Session (5h)", 0.0);
        let family = window("Claude/GPT 7d", 1.0);
        let family_codex = window("GPT Weekly (7d)", 1.0);
        let weekly = usage::QuotaWindow { resets_at_ms: Some(T0 + 100), ..window("Weekly (7d)", 1.0) };
        let other = usage::QuotaWindow { resets_at_ms: Some(T0 + 50), ..window("12h window", 0.9) };
        fx.live.tx.send(Event::Quota(codex, Ok(LiveQuota {
            limits: vec![five, family, family_codex, weekly, other], ..LiveQuota::default()
        }))).unwrap();
        let labels = |fx: &Fx| match fx.live.windows(codex) {
            State::Ready(windows, _) => windows.into_iter().map(|window| window.label).collect::<Vec<_>>(),
            state => panic!("{state:?}"),
        };
        fx.tick(&[], &[], T0);
        assert_eq!((labels(&fx), fx.text(codex).as_str()), (vec!["7d".to_owned(), "12h".into()], "100%/90% now"));
        // A window without a value gives way to one that has it.
        fx.tick(&[], &[], T0 + 50);
        assert_eq!(labels(&fx), ["5h", "7d"]);
    }

    #[test]
    fn agy_picker_ranks_windows_but_crew_keeps_fixed_slots() {
        let mut fx = Fx::new();
        fx.cfg.frag.agents.push("agy".into());
        fx.live.tx.send(Event::Quota(AgentKind::Agy, Ok(LiveQuota {
            limits: vec![window("Session (5h)", 0.0), window("Weekly (7d)", 1.0),
                window("Claude/GPT 5h", 0.1), window("Claude/GPT 7d", 0.52)], ..LiveQuota::default()
        }))).unwrap();
        fx.tick(&[], &[], T0);
        let State::Ready(windows, _) = fx.live.windows(AgentKind::Agy) else { panic!() };
        assert_eq!(windows.iter().map(|window| window.label.as_str()).collect::<Vec<_>>(), ["7d", "3P 5h", "3P 7d"]);
        let crew = |fx: &Fx| {
            let State::Ready(slots, _) = fx.live.crew_agy() else { panic!() };
            assert_eq!(slots.iter().map(|w| w.label.as_str()).collect::<Vec<_>>(), ["5h", "7d", "3P 7d"]);
            slots.into_iter().map(|w| w.used.ok()).collect::<Vec<_>>()
        };
        assert_eq!(crew(&fx), [Some(0.0), Some(1.0), Some(0.52)]);
        fx.live.tx.send(Event::Quota(AgentKind::Agy, Ok(LiveQuota {
            limits: vec![window("Claude/GPT 5h", 1.0), window("Session (5h)", 0.9)],
            ..LiveQuota::default()
        }))).unwrap();
        fx.tick(&[], &[], T0 + 1);
        assert_eq!(crew(&fx), [Some(0.9), None, None]);
        fx.live.tx.send(Event::Quota(AgentKind::Agy, Ok(LiveQuota {
            unused_weekly: vec![window("Claude/GPT 7d", 0.0)], ..LiveQuota::default()
        }))).unwrap();
        fx.tick(&[], &[], T0 + 2);
        assert_eq!(crew(&fx), [None, None, Some(0.0)]);
        fx.tick(&[], &[], T0 + 2 + QUOTA_MAX_MS);
        assert_eq!(crew(&fx), [None, None, None]);
    }

    #[test]
    fn a_reset_hides_only_the_ended_window_and_does_not_poll_early() {
        let mut fx = Fx::new();
        *fx.fake.resets_at_ms.lock().unwrap() = [Some(T0 + 10_000), None];
        fx.settle(&[C], &[], T0);
        fx.tick(&[C], &[], T0 + 9_999);
        assert_eq!(fx.text(C), "50%/10% now");
        fx.tick(&[C], &[], T0 + 10_000);
        assert_eq!(fx.text(C), "the window was reset/10% 10s");
        assert!(matches!(fx.live.quota(C), State::Ready(quota, _) if quota.limits == [window("Weekly (7d)", 0.1)]));
        assert!(!fx.live.refreshing(&[C]));
        *fx.fake.resets_at_ms.lock().unwrap() = [None; 2];
        fx.settle(&[C], &[], T0 + FIVE);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (2, "50%/10% now"));
    }

    #[test]
    fn pushes_renew_only_the_reported_window_and_keep_the_poll_deadline() {
        let mut fx = Fx::new();
        let push = |fx: &mut Fx, percent, now| {
            fx.live.tx.send(Event::Pushed(C, vec![window("Session (5h)", percent)])).unwrap();
            fx.tick(&[], &[], now);
        };
        push(&mut fx, 0.3, T0);
        assert_eq!(fx.text(C), "30% now");
        fx.settle(&[C], &[], T0 + 10_000);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (1, "50%/10% now"), "a push does not delay the first poll");
        push(&mut fx, 0.7, T0 + FIVE);
        let State::Ready(windows, _) = fx.live.windows(C) else { panic!("no windows") };
        assert_eq!(windows.iter().map(|window| (window.used.clone(), window.age_ms)).collect::<Vec<_>>(),
            [(Ok(0.7), 0), (Ok(0.1), FIVE - 10_000)]);
        fx.settle(&[C], &[], T0 + 10_000 + FIVE);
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
        assert!(fx.live.quotas(&fx.cfg).is_empty() && !fx.live.refreshing(&AgentKind::ALL));
        assert!(matches!(fx.live.quota(C), State::Unavailable(_)));
    }
}
