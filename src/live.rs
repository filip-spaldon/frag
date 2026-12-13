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

/// How old a value may get before it is fetched again, while something needs it.
const INTERVAL_MS: i64 = 60_000;
/// Longest wait after repeated failures.
const MAX_BACKOFF_MS: i64 = 15 * 60_000;
/// Time before a value expires without a renewal.
const EXPIRE_MS: i64 = 2 * INTERVAL_MS;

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

/// Where the values come from. Called on background threads only.
pub trait Fetch: Send + Sync {
    fn quota(&self, paths: &Paths, cfg: &Config, agent: AgentKind) -> Result<LiveQuota, String>;
    fn models(&self, paths: &Paths, cfg: &Config, agent: AgentKind) -> Result<Vec<ModelInfo>, String>;
}

/// Asks the agents themselves.
struct AgentFetch;

impl Fetch for AgentFetch {
    fn quota(&self, paths: &Paths, cfg: &Config, agent: AgentKind) -> Result<LiveQuota, String> {
        let quota = usage::fetch_live(paths, cfg, agent);
        quota.status.clone().map_or(Ok(quota), Err)
    }

    fn models(&self, paths: &Paths, cfg: &Config, agent: AgentKind) -> Result<Vec<ModelInfo>, String> {
        crate::crew::driver::catalog::fetch(paths, cfg, agent)
            .map_err(|error| error.to_string().lines().next().unwrap_or_default().chars().take(60).collect())
    }
}

/// MOCK values for UI checks (`FRAG_CREW_MOCK_SCRIPT`); no agent or network is used. The optional
/// JSON file in `FRAG_LIVE_MOCK` is read on every fetch: `{"claude": 41, "codex": "reason"}` gives
/// a 5h percentage or a failure per agent.
struct MockFetch;

impl Fetch for MockFetch {
    fn quota(&self, _: &Paths, _: &Config, agent: AgentKind) -> Result<LiveQuota, String> {
        let file = std::env::var_os("FRAG_LIVE_MOCK").and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()).unwrap_or_default();
        let value = &file[agent.as_str()];
        if let Some(reason) = value.as_str() { return Err(reason.into()); }
        let percent = value.as_f64().unwrap_or([33.0, 12.0, 5.0][agent.index()]) / 100.0;
        Ok(LiveQuota {
            source: "mock".into(), fetched_at_ms: now_ms(),
            limits: vec![usage::QuotaWindow { label: "Session (5h)".into(), percent, resets_at_ms: None }],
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
    Quota(AgentKind, Result<LiveQuota, String>),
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
    /// Why the last fetch failed.
    error: Option<String>,
    /// Not fetched again before this time (epoch ms; the wall clock also runs during suspend).
    next: i64,
    failures: u32,
    running: bool,
}

impl<T> Slot<T> {
    fn new(state: State<T>) -> Self { Self { state, error: None, next: 0, failures: 0, running: false } }

    fn due(&self, now: i64) -> bool {
        // A clock set back must not stop the refresh.
        !self.running && (now >= self.next || self.next - now > MAX_BACKOFF_MS)
    }

    /// `keep`: a failed renewal leaves the last value until it expires.
    fn finish(&mut self, result: Result<T, String>, now: i64, keep: bool) {
        self.running = false;
        match result {
            Ok(value) => {
                self.state = State::Ready(value, now);
                self.error = None;
                self.failures = 0;
                self.next = now + INTERVAL_MS;
            }
            Err(error) => {
                self.next = now + (INTERVAL_MS << self.failures.min(8)).min(MAX_BACKOFF_MS);
                self.failures += 1;
                if !keep || !matches!(self.state, State::Ready(..)) { self.state = State::Unavailable(error.clone()); }
                self.error = Some(error);
            }
        }
    }

    fn expire(&mut self, now: i64) {
        if let State::Ready(_, at) = self.state && !(0..=EXPIRE_MS).contains(&(now - at)) {
            self.state = self.error.clone().map_or(State::Loading, State::Unavailable);
        }
    }
}

struct QuotaSlot {
    snapshot: Slot<LiveQuota>,
    /// Full polls and individual pushes can renew different windows.
    window_at: BTreeMap<String, i64>,
    reset: Option<i64>,
}

impl QuotaSlot {
    fn schedule_reset(&mut self, now: i64) {
        self.reset = match &self.snapshot.state {
            State::Ready(quota, _) => quota.limits.iter().filter_map(|window| window.resets_at_ms)
                .filter(|&reset| reset > now).min(),
            _ => None,
        };
    }

    fn current(&self, window: &usage::QuotaWindow, polled_at: i64, now: i64) -> bool {
        let at = self.window_at.get(&window.label).copied().unwrap_or(polled_at);
        (0..=EXPIRE_MS).contains(&(now - at)) && window.resets_at_ms.is_none_or(|reset| reset > now)
    }

    fn finish(&mut self, result: Result<LiveQuota, String>, now: i64) {
        self.snapshot.finish(result, now, false);
        self.window_at.clear();
        self.schedule_reset(now);
    }

    fn push(&mut self, windows: Vec<usage::QuotaWindow>, now: i64) {
        let (quota, at) = match &mut self.snapshot.state {
            State::Ready(quota, at) => (quota, at),
            _ => {
                self.window_at.clear();
                self.snapshot.state = State::Ready(LiveQuota { source: "running role".into(), ..LiveQuota::default() }, now);
                let State::Ready(quota, at) = &mut self.snapshot.state else { unreachable!() };
                (quota, at)
            }
        };
        // Preserve the full poll timestamp for windows the push omitted.
        for old in &quota.limits { self.window_at.entry(old.label.clone()).or_insert(*at); }
        for window in windows {
            self.window_at.insert(window.label.clone(), now);
            match quota.limits.iter_mut().find(|old| old.label == window.label) {
                Some(old) => *old = window,
                None => quota.limits.push(window),
            }
        }
        (*at, quota.fetched_at_ms) = (now, now);
        self.snapshot.error = None;
        self.schedule_reset(now);
    }

    fn tick(&mut self, now: i64) {
        self.snapshot.expire(now);
        if self.reset.is_some_and(|reset| reset <= now) {
            self.snapshot.next = 0;
            self.schedule_reset(now);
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
        let quotas = slots(off).into_iter().map(|(agent, snapshot)| (agent,
            QuotaSlot { snapshot, window_at: BTreeMap::new(), reset: None })).collect();
        Self { fetch, quotas, models: slots(off), now: 0, tx, rx }
    }

    /// Fetches nothing. The default of an `App`, so a test never starts an agent.
    pub fn off() -> Self { Self::build(None) }

    #[cfg(test)]
    pub fn with(fetch: Arc<dyn Fetch>) -> Self { Self::build(Some(fetch)) }

    /// The service of a running TUI: mock values in mock fixture mode, else the real agents.
    pub fn start(paths: &Paths) -> Self {
        if std::env::var_os("FRAG_CREW_MOCK_SCRIPT").is_some() { return Self::build(Some(Arc::new(MockFetch))); }
        // frag's own files of earlier versions; nothing reads them now.
        let _ = remove_old_cache(&paths.data_dir, c"usage-cache.json");
        let _ = remove_old_cache(&paths.agy_root().join("antigravity-cli/cache"), c"frag-models.tsv");
        let live = Self::build(Some(Arc::new(AgentFetch)));
        *PUSH.lock().unwrap_or_else(|e| e.into_inner()) = Some(live.tx.clone());
        live
    }

    pub fn quota(&self, agent: AgentKind) -> State<LiveQuota> {
        let slot = &self.quotas[&agent];
        let State::Ready(quota, at) = &slot.snapshot.state else { return slot.snapshot.state.clone() };
        let mut current = quota.clone();
        current.limits.retain(|window| slot.current(window, *at, self.now));
        if current.limits.len() < quota.limits.len() {
            if current.limits.is_empty() { return State::Unavailable("quota windows expired".into()); }
            current.status = Some("some quota windows unavailable".into());
        }
        State::Ready(current, *at)
    }

    /// The models `agent` offers now. Fetched while a dialog or tab that shows models is open.
    pub fn models(&self, agent: AgentKind) -> &State<Vec<ModelInfo>> { &self.models[&agent].state }

    /// A quota fetch of one of `agents` is running.
    pub fn refreshing(&self, agents: &[AgentKind]) -> bool { agents.iter().any(|agent| self.quotas[agent].snapshot.running) }

    /// Short quota text for each enabled agent. A current, exhausted general window
    /// takes precedence over the 5h percentage. Empty when the service is off.
    pub fn short_quotas(&self, cfg: &Config) -> Vec<(AgentKind, String)> {
        if self.fetch.is_none() { return Vec::new(); }
        cfg.enabled_agents().into_iter().map(|agent| {
            let slot = &self.quotas[&agent];
            let text = match &slot.snapshot.state {
                State::Loading => "…".into(),
                State::Unavailable(_) => "unavailable".into(),
                State::Ready(quota, at) => {
                    let current = |window: &usage::QuotaWindow| slot.current(window, *at, self.now);
                    let blocker = quota.limits.iter().filter(|window| window.percent >= 1.0 && current(window))
                        .filter_map(|window| general_window_label(&window.label).map(|label| (label, window.resets_at_ms)))
                        .max_by_key(|(_, reset)| *reset);
                    if let Some((label, _)) = blocker {
                        format!("{label} 100%")
                    } else {
                        match quota.limits.iter().find(|limit| matches!(limit.label.as_str(), "Session (5h)" | "5h window"))
                        {
                            Some(limit) if current(limit) => format!("{:.0}%", limit.percent * 100.0),
                            Some(_) => "unavailable".into(),
                            None => "—".into(),
                        }
                    }
                }
            };
            (agent, text)
        }).collect()
    }

    /// Asks again at the next tick, also during a back-off.
    pub fn force_quota(&mut self, agents: &[AgentKind]) {
        for agent in agents { self.quotas.get_mut(agent).unwrap().snapshot.next = 0; }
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
                Event::Models(agent, result) => self.models.get_mut(&agent).unwrap().finish(result, now, true),
                Event::Pushed(agent, windows) => self.quotas.get_mut(&agent).unwrap().push(windows, now),
            }
        }
        for slot in self.quotas.values_mut() { slot.tick(now); }
        for slot in self.models.values_mut() { slot.expire(now); }
        for &agent in &need.quota {
            let slot = &mut self.quotas.get_mut(&agent).unwrap().snapshot;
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
fn guard<T>(fetch: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(fetch)).unwrap_or_else(|_| Err("fetch failed".into()))
}

fn spawn(fetch: &Arc<dyn Fetch>, tx: &Sender<Event>, paths: &Paths, cfg: &Config,
    run: impl FnOnce(&dyn Fetch, &Paths, &Config) -> Event + Send + 'static) {
    let (fetch, tx, paths, cfg) = (Arc::clone(fetch), tx.clone(), paths.clone(), cfg.clone());
    std::thread::spawn(move || { let _ = tx.send(run(fetch.as_ref(), &paths, &cfg)); });
}

// usage.rs prefixes family-specific windows. Only its unprefixed labels can
// describe a limit for the agent as a whole. The 5h window is the usual fallback.
fn general_window_label(label: &str) -> Option<&str> {
    match label {
        "Weekly (7d)" => Some("7d"),
        "Limit" => Some("limit"),
        "5h window" => None,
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
        fn quota(&self, _: &Paths, _: &Config, agent: AgentKind) -> Result<LiveQuota, String> {
            self.calls.lock().unwrap().push(("quota", agent));
            drop(self.gate.lock().unwrap());
            let percent = self.quota.lock().unwrap().get(&agent).cloned().unwrap_or(Ok(0.5))?;
            let weekly = self.weekly.lock().unwrap().get(&agent).copied().unwrap_or(0.1);
            Ok(LiveQuota { limits: vec![window("Session (5h)", percent), window("Weekly (7d)", weekly)], ..Default::default() })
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
            while self.live.quotas.values().any(|s| s.snapshot.running) || self.live.models.values().any(|s| s.running) {
                assert!(Instant::now() < end, "a fetch did not end");
                std::thread::sleep(Duration::from_millis(1));
                self.tick(&[], models, now);
            }
        }
        fn text(&self, agent: AgentKind) -> String {
            self.live.short_quotas(&self.cfg).into_iter().find(|(a, _)| *a == agent).unwrap().1
        }
    }

    const C: AgentKind = AgentKind::Claude;
    const T0: i64 = 1_800_000_000_000;

    #[test]
    fn only_viewed_agents_are_polled_and_only_when_due() {
        let mut fx = Fx::new();
        for i in 0..5 { fx.settle(&[], &[], T0 + i * INTERVAL_MS); }
        assert_eq!(fx.fake.count("quota"), 0);
        assert_eq!(fx.text(C), "…");
        fx.settle(&[C], &[], T0);
        assert_eq!(*fx.fake.calls.lock().unwrap(), [("quota", C)]);
        assert_eq!((fx.text(C).as_str(), fx.text(AgentKind::Codex).as_str()), ("50%", "…"));
        fx.settle(&[C], &[], T0 + INTERVAL_MS - 1);
        assert_eq!(fx.fake.count("quota"), 1);
        fx.fake.set(C, Ok(0.61));
        fx.settle(&[C], &[], T0 + INTERVAL_MS);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (2, "61%"));
        // Nobody looked for hours: the old number is gone before the new one is there.
        fx.tick(&[], &[], T0 + 100 * INTERVAL_MS);
        assert_eq!(fx.text(C), "…");
        assert_eq!(std::fs::read_dir(fx.dir.path()).unwrap().count(), 0, "nothing is written");
    }

    #[test]
    fn one_fetch_per_agent_is_in_flight() {
        let mut fx = Fx::new();
        let fake = fx.fake.clone();
        let gate = fake.gate.lock().unwrap();
        for i in 0..5 {
            fx.live.force_quota(&[C]);
            fx.tick(&[C], &[], T0 + i * INTERVAL_MS);
        }
        assert!(fx.live.refreshing(&[C]) && !fx.live.refreshing(&[AgentKind::Codex]));
        drop(gate);
        fx.settle(&[], &[], T0 + 5 * INTERVAL_MS);
        assert_eq!(fake.count("quota"), 1);
    }

    #[test]
    fn quota_failures_hide_previous_values_and_back_off() {
        let mut fx = Fx::new();
        fx.settle(&[C], &[], T0);
        fx.fake.set(C, Err("rate limited (429)"));
        fx.settle(&[C], &[], T0 + INTERVAL_MS);
        assert_eq!(fx.text(C), "unavailable");
        assert_eq!(fx.live.quota(C), State::Unavailable("rate limited (429)".into()));
        // One more try after a minute, then the wait doubles.
        fx.settle(&[C], &[], T0 + 2 * INTERVAL_MS);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (3, "unavailable"));
        fx.settle(&[C], &[], T0 + EXPIRE_MS + 1);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (3, "unavailable"));
        fx.settle(&[C], &[], T0 + 4 * INTERVAL_MS - 1);
        assert_eq!(fx.fake.count("quota"), 3);
        fx.settle(&[C], &[], T0 + 4 * INTERVAL_MS);
        assert_eq!(fx.fake.count("quota"), 4);
        assert_eq!(fx.live.quota(C), State::Unavailable("rate limited (429)".into()));
        // `r` does not wait for the back-off; a clock set back does not stop the refresh either.
        fx.live.force_quota(&[C]);
        fx.fake.set(C, Ok(0.2));
        fx.settle(&[C], &[], T0 + 4 * INTERVAL_MS + 1);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (5, "20%"));
        fx.settle(&[C], &[], T0 - 100 * INTERVAL_MS);
        assert_eq!(fx.fake.count("quota"), 6);
        // A first fetch that fails has nothing to keep.
        fx.fake.set(AgentKind::Codex, Err("not signed in"));
        fx.settle(&[AgentKind::Codex], &[], T0);
        assert_eq!(fx.text(AgentKind::Codex), "unavailable");
    }

    #[test]
    fn viewed_catalogs_refresh_every_minute_and_expire_after_failure() {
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
        assert!(matches!(fx.live.models(C), State::Ready(..)));
        fx.settle(&[], &[C], T0 + 3 * INTERVAL_MS + 1);
        assert_eq!(*fx.live.models(C), State::Unavailable("timed out".into()));
        assert_eq!(fx.fake.count("quota"), 0);
    }

    #[test]
    fn short_quota_shows_the_current_general_window_that_blocks() {
        let mut fx = Fx::new();
        let agy = AgentKind::Agy;
        fx.cfg.frag.agents.push("agy".into());
        let five = window("Session (5h)", 0.0);
        let family = window("Claude/GPT 7d", 1.0);
        let family_codex = window("GPT Weekly (7d)", 1.0);
        let weekly = usage::QuotaWindow { resets_at_ms: Some(T0 + 100), ..window("Weekly (7d)", 1.0) };
        let other = usage::QuotaWindow { resets_at_ms: Some(T0 + 50), ..window("12h window", 1.0) };
        fx.live.tx.send(Event::Quota(agy, Ok(LiveQuota {
            limits: vec![five, family, family_codex, weekly, other], ..LiveQuota::default()
        }))).unwrap();
        fx.tick(&[], &[], T0);
        assert_eq!(fx.text(agy), "7d 100%");
        fx.tick(&[], &[], T0 + 100);
        assert_eq!(fx.text(agy), "0%");

        fx.live.tx.send(Event::Pushed(agy, vec![window("12h window", 1.0)])).unwrap();
        fx.tick(&[], &[], T0 + 100);
        assert_eq!(fx.text(agy), "12h 100%");
        fx.live.tx.send(Event::Quota(agy, Err("offline".into()))).unwrap();
        fx.tick(&[], &[], T0 + 100);
        assert_eq!(fx.text(agy), "unavailable");
    }

    #[test]
    fn quota_reset_hides_only_the_ended_window_and_polls_early() {
        let mut fx = Fx::new();
        let mut short = window("Session (5h)", 0.8);
        short.resets_at_ms = Some(T0 + 10_000);
        let weekly = window("Weekly (7d)", 0.2);
        fx.live.tx.send(Event::Quota(C, Ok(LiveQuota {
            limits: vec![short, weekly.clone()], ..LiveQuota::default()
        }))).unwrap();
        fx.tick(&[C], &[], T0 + 9_999);
        assert_eq!(fx.text(C), "80%");
        assert!(!fx.live.refreshing(&[C]));
        fx.tick(&[C], &[], T0 + 10_000);
        assert_eq!(fx.text(C), "unavailable");
        assert!(matches!(fx.live.quota(C), State::Ready(quota, _) if quota.limits == [weekly]));
        assert!(fx.live.refreshing(&[C]));
        fx.settle(&[], &[], T0 + 10_000);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (1, "50%"));
    }

    #[test]
    fn repeated_partial_pushes_do_not_delay_the_first_poll() {
        let mut fx = Fx::new();
        for now in [T0, T0 + 10_000] {
            fx.live.tx.send(Event::Pushed(C, vec![window("Session (5h)", 0.3)])).unwrap();
            fx.tick(&[], &[], now);
            assert_eq!(fx.text(C), "30%");
        }
        fx.settle(&[C], &[], T0 + 10_000);
        assert_eq!(fx.fake.count("quota"), 1);
        assert!(matches!(fx.live.quota(C), State::Ready(quota, _) if quota.limits.len() == 2));
    }

    #[test]
    fn pushes_renew_only_the_reported_window_and_keep_the_poll_deadline() {
        let mut fx = Fx::new();
        fx.settle(&[C], &[], T0);
        for now in [T0 + 30_000, T0 + EXPIRE_MS + 1] {
            fx.live.tx.send(Event::Pushed(C, vec![window("Session (5h)", 0.7)])).unwrap();
            fx.tick(&[], &[], now);
        }
        assert_eq!(fx.text(C), "70%");
        assert!(matches!(fx.live.quota(C), State::Ready(quota, _) if quota.limits.len() == 1));
        fx.settle(&[C], &[], T0 + EXPIRE_MS + 1);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (2, "50%"));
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
        assert!(fx.live.short_quotas(&fx.cfg).is_empty() && !fx.live.refreshing(&AgentKind::ALL));
        assert!(matches!(fx.live.quota(C), State::Unavailable(_)));
    }
}
