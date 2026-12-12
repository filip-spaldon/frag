use crate::cli::Ctx;
use crate::crew::{driver::DriverSource, engine::{self, Command, Engine}};
use crate::store::Store;
use anyhow::{Result, ensure};
use std::collections::BTreeMap;
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
use std::thread::JoinHandle;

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

    pub fn is_running(&self) -> bool { !self.jobs.is_empty() }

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
        for sid in self.jobs.keys() {
            let _ = engine::enqueue_user(store, sid, Command::Stop, None);
        }
        for (_, job) in std::mem::take(&mut self.jobs) {
            let _ = job.join();
        }
    }
}
