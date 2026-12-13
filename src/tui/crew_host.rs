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
    git: BTreeMap<String, Arc<crate::crew::changes::GitCancellation>>,
    changes: Arc<AtomicU64>,
    seen: u64,
    /// Results of threads that ended while `start` or `submit` ran; the next `poll` reports them.
    ended: Vec<(String, Result<String>)>,
}

impl CrewHost {
    #[cfg(test)]
    pub fn start(&mut self, engine: Engine, command: Command) -> Result<()> {
        self.poll_finished();
        let sid = engine.id().to_owned();
        ensure!(!self.contains(&sid), "crew {sid} is already running here");
        let hosted = engine::host(engine, command, Arc::clone(&self.changes), None)?;
        self.register(sid, hosted);
        Ok(())
    }

    pub fn changes(&self) -> Arc<AtomicU64> { Arc::clone(&self.changes) }

    pub fn register(&mut self, sid: String, hosted: engine::Hosted) {
        self.git.insert(sid.clone(), hosted.git);
        self.jobs.insert(sid, hosted.job);
    }

    pub fn submit(&mut self, ctx: &Ctx, sid: &str, source: DriverSource,
        command: Command, request: Option<i64>) -> Result<i64> {
        self.poll_finished();
        if self.contains(sid)
            && let Some(item) = engine::enqueue_running_user(&ctx.store, &ctx.paths, sid, &command, request)?
        {
            return Ok(item);
        }
        self.poll_finished();
        let engine = Engine::restore(Store::open(&ctx.paths.db)?, ctx.paths.clone(), sid, source)?;
        let hosted = engine::host(engine, Command::Run, Arc::clone(&self.changes), Some((command, request)))?;
        let request = hosted.request.expect("hosted command has an inbox ID");
        self.register(sid.to_owned(), hosted);
        Ok(request)
    }

    /// Hosts a crew nobody runs so its engine can wait for a rate limit and resume it.
    pub fn resume(&mut self, ctx: &Ctx, sid: &str, source: DriverSource) -> Result<()> {
        self.poll_finished();
        ensure!(!self.contains(sid), "crew {sid} is already running here");
        let engine = Engine::restore(Store::open(&ctx.paths.db)?, ctx.paths.clone(), sid, source)?;
        let hosted = engine::host(engine, Command::Run, Arc::clone(&self.changes), None)?;
        self.register(sid.to_owned(), hosted);
        Ok(())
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
        for git in self.git.values() { git.cancel(); }
        for sid in self.running() {
            let status: String = store.conn.query_row("SELECT status FROM crews WHERE session_id=?1", [&sid], |r| r.get(0))
                .unwrap_or_default();
            // A crew paused for a rate limit only waits: it keeps its state and the next frag resumes it.
            let command = match status.as_str() { "running" => Command::Pause, "paused" | "done" => Command::Release, _ => Command::Stop };
            let _ = engine::enqueue_user(store, &sid, command, None);
        }
    }

    fn poll_finished(&mut self) {
        let finished: Vec<_> = self.jobs.iter().filter(|(_, job)| job.is_finished())
            .map(|(sid, _)| sid.clone()).collect();
        for sid in finished {
            self.git.remove(&sid);
            let result = self.jobs.remove(&sid).unwrap().join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("crew worker panicked")));
            self.ended.push((sid, result));
        }
    }

    pub fn poll(&mut self) -> (bool, Vec<(String, Result<String>)>) {
        self.poll_finished();
        let completed = std::mem::take(&mut self.ended);
        let current = self.changes.load(Ordering::Relaxed);
        let changed = self.seen != current || !completed.is_empty();
        self.seen = current;
        (changed, completed)
    }

    pub fn shutdown(&mut self, store: &Store, pausing: bool) {
        let pause = if pausing { Duration::ZERO } else { Duration::from_secs(3) };
        let join = if pausing { Duration::from_secs(1) } else { Duration::from_secs(2) };
        self.shutdown_within(store, pause, join);
    }

    fn shutdown_within(&mut self, store: &Store, pause: Duration, join: Duration) {
        for git in self.git.values() { git.cancel(); }
        for git in self.git.values() { git.wait_for_git(); }
        self.request_pause(store);
        let deadline = Instant::now() + pause;
        while Instant::now() < deadline && self.jobs.values().any(|job| !job.is_finished()) {
            std::thread::sleep(Duration::from_millis(20));
        }
        // A crew that ignored the pause (it changed state meanwhile) is stopped.
        for sid in self.running() {
            let status = store.conn.query_row("SELECT status FROM crews WHERE session_id=?1", [&sid], |r| r.get::<_, String>(0));
            let command = if status.is_ok_and(|status| status == "done") { Command::Release } else { Command::Stop };
            let _ = engine::enqueue_user(store, &sid, command, None);
        }
        // Bounded: an engine stuck in a driver shutdown must not hang the exit. Such a thread is detached.
        let deadline = Instant::now() + join;
        while Instant::now() < deadline && self.jobs.values().any(|job| !job.is_finished()) {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.poll_finished();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn shutdown_releases_a_memory_pass_and_keeps_the_crew_done() -> Result<()> {
        use crate::config::Paths;
        use crate::crew::{config::CrewConfig, driver::mock::Script, engine::NewCrew, model::Changes};
        let dir = tempfile::tempdir()?;
        let paths = Paths::with_home(&dir.path().join("home"));
        paths.ensure()?;
        let work = dir.path().join("work");
        std::fs::create_dir(&work)?;
        let script: Script = serde_json::from_value(serde_json::json!({
            "coordinator": [
                [
                    {"event":"tool_call","data":{"name":"crew_set_tasks","arguments":{"tasks":[{"title":"Fixture","verify_md":"Check fixture"},{"title":"Optional","verify_md":"None"}]}}},
                    {"event":"tool_call","data":{"name":"crew_task","arguments":{"id":2,"status":"skipped","note":"not needed"}}},
                    {"event":"tool_call","data":{"name":"crew_run","arguments":{"role":"executor","instruction":"Check fixture"}}}
                ],
                [{"event":"turn_done","data":{"text":"Finished fixture."}}],
                [{"event":"sleep_ms","data":{"ms":30_000}}]
            ],
            "executor": [[{"event":"tool_call","data":{"name":"crew_done","arguments":{"summary":"Checked fixture","verification":"Passed"}}}]]
        }))?;
        let store = Store::open(&paths.db)?;
        let engine = Engine::create(Store::open(&paths.db)?, paths, CrewConfig { changes: Changes::Off, ..CrewConfig::default() }, script,
            NewCrew { title: "Test", goal: "Check fixture", folder: &work, preset: "default", extra: &[], bypass_confirmation: None })?;
        let sid = engine.id().to_owned();
        let mut host = CrewHost::default();
        host.start(engine, Command::Run)?;
        let status = || store.conn.query_row("SELECT status, json_extract(runtime_json,'$.active.memory_pass') FROM crews WHERE session_id=?1",
            [&sid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<bool>>(1)?)));
        let deadline = Instant::now() + Duration::from_secs(5);
        while status()?.1 != Some(true) {
            ensure!(Instant::now() < deadline && host.is_running(), "memory pass did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        host.shutdown_within(&store, Duration::from_secs(1), Duration::from_secs(1));
        assert!(!host.is_running());
        assert_eq!(status()?, ("done".into(), None));
        Ok(())
    }

    #[test]
    fn shutdown_cancels_git_capture_reaps_the_filter_and_releases_the_index_lock() -> Result<()> {
        use crate::config::Paths;
        use crate::crew::{config::CrewConfig, driver::mock::Script, engine::NewCrew, model::{Changes, Check}};
        use std::{fs, process::Command as Process};
        let dir = tempfile::tempdir()?;
        let paths = Paths::with_home(&dir.path().join("home"));
        paths.ensure()?;
        let work = dir.path().join("work");
        fs::create_dir(&work)?;
        let git = |args: &[&str]| -> Result<Vec<u8>> {
            let result = Process::new("git").current_dir(&work).args(args).output()?;
            ensure!(result.status.success(), "git: {}", String::from_utf8_lossy(&result.stderr));
            Ok(result.stdout)
        };
        git(&["init", "-qb", "base"])?;
        fs::write(work.join(".gitattributes"), "source filter=slow\n")?;
        git(&["add", ".gitattributes"])?;
        git(&["-c", "user.name=F", "-c", "user.email=f@example.invalid", "commit", "-qm", "Base"])?;
        git(&["config", "filter.slow.clean", "sleep 30 & echo $! > ../helper; wait"])?;
        let base = git(&["rev-parse", "HEAD"])?;
        let index = fs::read(work.join(".git/index"))?;
        let script: Script = serde_json::from_value(serde_json::json!({
            "coordinator": [[
                {"event":"tool_call","data":{"name":"crew_set_tasks","arguments":{"tasks":[{"title":"Fixture","verify_md":"Check fixture"}]}}},
                {"event":"tool_call","data":{"name":"crew_run","arguments":{"role":"executor","instruction":"Check fixture"}}}
            ]],
            "executor": [[
                {"event":"mock_write","data":{"path":"source","text":"fixture"}},
                {"event":"tool_call","data":{"name":"crew_done","arguments":{"summary":"Checked fixture","verification":"Passed"}}}
            ]]
        }))?;
        let store = Store::open(&paths.db)?;
        let cfg = CrewConfig { changes: Changes::Git, test: Check::Off, review: Check::Off, ..CrewConfig::default() };
        let engine = Engine::create(Store::open(&paths.db)?, paths, cfg, script,
            NewCrew { title: "Test", goal: "Check fixture", folder: &work, preset: "default", extra: &[], bypass_confirmation: None })?;
        let mut host = CrewHost::default();
        host.start(engine, Command::Run)?;
        let helper = dir.path().join("helper");
        let end = Instant::now() + Duration::from_secs(5);
        while !helper.exists() && Instant::now() < end { std::thread::sleep(Duration::from_millis(10)); }
        let lock = work.join(".git/index.lock");
        let locked = lock.exists();
        let start = Instant::now();
        host.shutdown_within(&store, Duration::from_secs(1), Duration::from_secs(1));
        assert!(locked, "capture never took the lock");
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(!host.is_running() && !lock.exists());
        assert_eq!(fs::read(work.join(".git/index"))?, index);
        assert_eq!(git(&["rev-parse", "HEAD"])?, base);
        crate::query_child::tests::assert_process_stopped(fs::read_to_string(helper)?.trim());
        Ok(())
    }

    #[test]
    fn shutdown_does_not_wait_for_a_stuck_engine_thread() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("frag.db")).unwrap();
        let (release, stuck) = mpsc::channel::<()>();
        let mut host = CrewHost::default();
        host.jobs.insert("stuck".into(), std::thread::spawn(move || { let _ = stuck.recv(); Ok("done".into()) }));
        let started = Instant::now();
        host.shutdown_within(&store, Duration::from_millis(50), Duration::from_millis(50));
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        drop(release);
    }

    #[test]
    fn a_result_found_while_starting_is_reported_by_the_next_poll() {
        let mut host = CrewHost::default();
        host.jobs.insert("a".into(), std::thread::spawn(|| Err(anyhow::anyhow!("boom"))));
        while !host.jobs["a"].is_finished() { std::thread::sleep(Duration::from_millis(5)); }
        host.poll_finished();
        let (changed, completed) = host.poll();
        assert!(changed && completed.len() == 1 && completed[0].1.is_err());
        assert!(host.poll().1.is_empty());
    }
}
