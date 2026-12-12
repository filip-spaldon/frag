use crate::cli::Ctx;
use crate::crew::{driver::DriverSource, engine::{self, Command, Engine}};
use crate::store::Store;
use anyhow::{Result, ensure};
use std::collections::BTreeMap;
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct CrewHost {
    jobs: BTreeMap<String, JoinHandle<Result<String>>>,
    changes: Arc<AtomicU64>,
    seen: u64,
}

impl CrewHost {
    pub fn start(&mut self, engine: Engine, command: Command) -> Result<()> {
        self.poll_finished();
        let sid = engine.id().to_owned();
        ensure!(!self.contains(&sid), "crew {sid} is already running here");
        let hosted = engine::host(engine, command, Arc::clone(&self.changes), None)?;
        self.jobs.insert(sid, hosted.job);
        Ok(())
    }

    pub fn submit(&mut self, ctx: &Ctx, sid: &str, source: DriverSource,
        command: Command, request: Option<i64>) -> Result<i64> {
        self.poll_finished();
        if self.contains(sid) {
            return engine::enqueue_user(&ctx.store, sid, command, request);
        }
        let engine = Engine::restore(Store::open(&ctx.paths.db)?, ctx.paths.clone(), sid, source)?;
        let hosted = engine::host(engine, Command::Run, Arc::clone(&self.changes), Some((command, request)))?;
        self.jobs.insert(sid.to_owned(), hosted.job);
        Ok(hosted.request.expect("hosted command has an inbox ID"))
    }

    pub fn contains(&self, sid: &str) -> bool { self.jobs.contains_key(sid) }

    pub fn is_running(&self) -> bool { self.jobs.values().any(|job| !job.is_finished()) }

    /// Sessions whose engine thread still runs here.
    pub fn running(&self) -> Vec<String> {
        self.jobs.iter().filter(|(_, job)| !job.is_finished()).map(|(sid, _)| sid.clone()).collect()
    }

    /// Asks every hosted crew to pause (a crew that cannot pause, such as one waiting for you,
    /// stops) and returns at once. The engines save their state and shut their drivers down.
    pub fn request_pause(&self, store: &Store) {
        for sid in self.running() {
            let running = store.conn.query_row("SELECT status='running' FROM crews WHERE session_id=?1", [&sid], |r| r.get(0))
                .unwrap_or(false);
            let _ = engine::enqueue_user(store, &sid, if running { Command::Pause } else { Command::Stop }, None);
        }
    }

    fn poll_finished(&mut self) -> Vec<(String, Result<String>)> {
        let finished: Vec<_> = self.jobs.iter().filter(|(_, job)| job.is_finished())
            .map(|(sid, _)| sid.clone()).collect();
        finished.into_iter().map(|sid| {
            let result = self.jobs.remove(&sid).unwrap().join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("crew worker panicked")));
            (sid, result)
        }).collect()
    }

    pub fn poll(&mut self) -> (bool, Vec<(String, Result<String>)>) {
        let completed = self.poll_finished();
        let current = self.changes.load(Ordering::Relaxed);
        let changed = self.seen != current || !completed.is_empty();
        self.seen = current;
        (changed, completed)
    }

    pub fn shutdown(&mut self, store: &Store) {
        self.request_pause(store);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && self.jobs.values().any(|job| !job.is_finished()) {
            std::thread::sleep(Duration::from_millis(20));
        }
        // A crew that ignored the pause (it changed state meanwhile) is stopped.
        for sid in self.running() {
            let _ = engine::enqueue_user(store, &sid, Command::Stop, None);
        }
        for (_, job) in std::mem::take(&mut self.jobs) {
            let _ = job.join();
        }
    }
}
