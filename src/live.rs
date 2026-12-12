//! Live quotas and model catalogs of the enabled agents, owned by the TUI (SPEC §14).
//!
//! Everything lives in memory. `tick` starts background fetches for the agents something on the
//! screen (or a hosted crew) needs and takes in their results; the UI thread never waits.

use crate::config::{Config, Paths};
use crate::model::{AgentKind, now_ms};
use crate::usage::{self, LiveQuota};
use serde_json::Value;
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

/// How old a value may get before it is fetched again, while something needs it.
const INTERVAL_MS: i64 = 60_000;
/// Longest wait after repeated failures.
const MAX_BACKOFF_MS: i64 = 15 * 60_000;
/// A quota that could not be renewed for this long is not shown any more.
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

/// The agents whose values are on the screen or used by a running crew.
#[derive(Default)]
pub struct Need {
    pub quota: Vec<AgentKind>,
    pub models: Vec<AgentKind>,
}

pub struct Live {
    fetch: Option<Arc<dyn Fetch>>,
    quotas: BTreeMap<AgentKind, Slot<LiveQuota>>,
    models: BTreeMap<AgentKind, Slot<Vec<ModelInfo>>>,
    /// Agents whose models were shown at the last tick: a newly opened dialog asks again.
    model_viewers: Vec<AgentKind>,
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
        Self { fetch, quotas: slots(off), models: slots(off), model_viewers: Vec::new(), tx, rx }
    }

    /// Fetches nothing. The default of an `App`, so a test never starts an agent.
    pub fn off() -> Self { Self::build(None) }

    #[cfg(test)]
    pub fn with(fetch: Arc<dyn Fetch>) -> Self { Self::build(Some(fetch)) }

    /// The service of a running TUI: mock values in mock fixture mode, else the real agents.
    pub fn start(paths: &Paths) -> Self {
        if std::env::var_os("FRAG_CREW_MOCK_SCRIPT").is_some() { return Self::build(Some(Arc::new(MockFetch))); }
        // frag's own files of earlier versions; nothing reads them now.
        let _ = std::fs::remove_file(paths.data_dir.join("usage-cache.json"));
        let _ = std::fs::remove_file(paths.agy_root().join("antigravity-cli/cache/frag-models.tsv"));
        let live = Self::build(Some(Arc::new(AgentFetch)));
        *PUSH.lock().unwrap_or_else(|e| e.into_inner()) = Some(live.tx.clone());
        live
    }

    pub fn quota(&self, agent: AgentKind) -> &State<LiveQuota> { &self.quotas[&agent].state }

    /// The models `agent` offers now. Fetched while a dialog or tab that shows models is open.
    pub fn models(&self, agent: AgentKind) -> &State<Vec<ModelInfo>> { &self.models[&agent].state }

    /// Why the last quota fetch failed while an earlier value is still shown.
    pub fn quota_error(&self, agent: AgentKind) -> Option<&str> { self.quotas[&agent].error.as_deref() }

    /// A quota fetch of one of `agents` is running.
    pub fn refreshing(&self, agents: &[AgentKind]) -> bool { agents.iter().any(|agent| self.quotas[agent].running) }

    /// The 5h window per enabled agent: `33%`, `…` while loading, `unavailable`, or `—` when the
    /// agent reports no such window. Empty when the service is off.
    pub fn five_hour(&self, cfg: &Config) -> Vec<(AgentKind, String)> {
        if self.fetch.is_none() { return Vec::new(); }
        cfg.enabled_agents().into_iter().map(|agent| (agent, match self.quota(agent) {
            State::Loading => "…".into(),
            State::Unavailable(_) => "unavailable".into(),
            State::Ready(quota, _) => quota.limits.iter().find(|limit| limit.label.to_lowercase().contains("5h"))
                .map_or_else(|| "—".into(), |limit| format!("{:.0}%", limit.percent * 100.0)),
        })).collect()
    }

    /// Asks again at the next tick, also during a back-off.
    pub fn force_quota(&mut self, agents: &[AgentKind]) {
        for agent in agents { self.quotas.get_mut(agent).unwrap().next = 0; }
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
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Quota(agent, result) => self.quotas.get_mut(&agent).unwrap().finish(result, now, true),
                Event::Models(agent, result) => self.models.get_mut(&agent).unwrap().finish(result, now, false),
                Event::Pushed(agent, windows) => self.pushed(agent, windows, now),
            }
        }
        for slot in self.quotas.values_mut() { slot.expire(now); }
        for &agent in &need.quota {
            let slot = self.quotas.get_mut(&agent).unwrap();
            if !slot.due(now) { continue; }
            slot.running = true;
            spawn(&fetch, &self.tx, paths, cfg, move |fetch, paths, cfg| Event::Quota(agent, guard(|| fetch.quota(paths, cfg, agent))));
        }
        for &agent in &need.models {
            let slot = self.models.get_mut(&agent).unwrap();
            let opened = !self.model_viewers.contains(&agent);
            if opened { slot.expire(now); }
            if !slot.due(now) || (!opened && matches!(slot.state, State::Ready(..))) { continue; }
            slot.running = true;
            spawn(&fetch, &self.tx, paths, cfg, move |fetch, paths, cfg| Event::Models(agent, guard(|| fetch.models(paths, cfg, agent))));
        }
        self.model_viewers.clone_from(&need.models);
    }

    fn pushed(&mut self, agent: AgentKind, windows: Vec<usage::QuotaWindow>, now: i64) {
        let slot = self.quotas.get_mut(&agent).unwrap();
        if let State::Ready(quota, at) = &mut slot.state {
            // The age counts for all windows: it starts again only when every one was renewed.
            let all = quota.limits.iter().all(|old| windows.iter().any(|new| new.label == old.label));
            for new in windows {
                match quota.limits.iter_mut().find(|old| old.label == new.label) {
                    Some(old) => *old = new,
                    None => quota.limits.push(new),
                }
            }
            if all {
                (*at, quota.fetched_at_ms) = (now, now);
                slot.error = None;
                slot.failures = 0;
                slot.next = now + INTERVAL_MS;
            }
        } else {
            // Only what the role reported is known; the next fetch brings the rest.
            slot.state = State::Ready(LiveQuota {
                source: "running role".into(), limits: windows, fetched_at_ms: now, ..LiveQuota::default()
            }, now);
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

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Answers from a script the test changes while the service runs.
    #[derive(Default)]
    pub struct Fake {
        pub quota: Mutex<BTreeMap<AgentKind, Result<f64, String>>>,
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
            Ok(LiveQuota { limits: vec![window("Session (5h)", percent), window("Weekly (7d)", 0.1)], ..Default::default() })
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
        fn text(&self, agent: AgentKind) -> String {
            self.live.five_hour(&self.cfg).into_iter().find(|(a, _)| *a == agent).unwrap().1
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
    fn failures_back_off_and_an_unrenewed_value_becomes_unavailable() {
        let mut fx = Fx::new();
        fx.settle(&[C], &[], T0);
        fx.fake.set(C, Err("rate limited (429)"));
        fx.settle(&[C], &[], T0 + INTERVAL_MS);
        assert_eq!((fx.text(C).as_str(), fx.live.quota_error(C)), ("50%", Some("rate limited (429)")));
        // One more try before the value expires, then the wait doubles.
        fx.settle(&[C], &[], T0 + 2 * INTERVAL_MS);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (3, "50%"));
        fx.settle(&[C], &[], T0 + EXPIRE_MS + 1);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (3, "unavailable"));
        fx.settle(&[C], &[], T0 + 4 * INTERVAL_MS - 1);
        assert_eq!(fx.fake.count("quota"), 3);
        fx.settle(&[C], &[], T0 + 4 * INTERVAL_MS);
        assert_eq!(fx.fake.count("quota"), 4);
        assert_eq!(*fx.live.quota(C), State::Unavailable("rate limited (429)".into()));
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
    fn models_are_fetched_when_a_dialog_opens() {
        let mut fx = Fx::new();
        assert_eq!(*fx.live.models(C), State::Loading);
        fx.settle(&[], &[C], T0);
        assert!(matches!(fx.live.models(C), State::Ready(list, _) if list[0].id == "claude-model"));
        // It stays open: no polling. Reopened later: asked again.
        fx.settle(&[], &[C], T0 + 10 * INTERVAL_MS);
        assert_eq!(fx.fake.count("models"), 1);
        fx.settle(&[], &[], T0 + 11 * INTERVAL_MS);
        *fx.fake.models.lock().unwrap() = Some("timed out".into());
        fx.settle(&[], &[C], T0 + 12 * INTERVAL_MS);
        assert_eq!(fx.fake.count("models"), 2);
        assert_eq!(*fx.live.models(C), State::Unavailable("timed out".into()));
        assert_eq!(fx.fake.count("quota"), 0);
    }

    #[test]
    fn pushed_windows_update_the_value_and_its_age_only_when_complete() {
        let mut fx = Fx::new();
        fx.live.pushed(C, vec![window("Session (5h)", 0.3)], T0);
        assert_eq!(fx.text(C), "30%");
        fx.settle(&[C], &[], T0);
        assert_eq!((fx.fake.count("quota"), fx.text(C).as_str()), (1, "50%"));
        fx.live.pushed(C, vec![window("Session (5h)", 0.7)], T0 + 30_000);
        assert!(matches!(fx.live.quota(C), State::Ready(quota, T0) if quota.limits.len() == 2));
        fx.live.pushed(C, vec![window("Session (5h)", 0.8), window("Weekly (7d)", 0.2)], T0 + 30_000);
        assert_eq!(fx.text(C), "80%");
        fx.settle(&[C], &[], T0 + INTERVAL_MS);
        assert_eq!(fx.fake.count("quota"), 1, "a full push replaces a fetch");
    }

    #[test]
    fn off_fetches_nothing() {
        let mut fx = Fx::new();
        fx.live = Live::off();
        fx.settle(&[C], &[C], T0);
        assert!(fx.live.five_hour(&fx.cfg).is_empty() && !fx.live.refreshing(&AgentKind::ALL));
        assert!(matches!(fx.live.quota(C), State::Unavailable(_)));
    }
}
