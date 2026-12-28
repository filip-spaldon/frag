//! The crew's flow as a pure state machine: what runs next after each event. No database, clock or
//! driver; the runner feeds it inputs and carries out its actions.
//!
//! The runner reports the end of every turn it started (`CoordinatorDone`, `JobDone`), also of a
//! turn it interrupted after `Stop` or `Cancel`; until then nothing else starts.

use super::{JobId, TaskId};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

/// Rounds of jobs and their results per user message before frag asks whether to go on.
const ROUNDS: u32 = 3;

/// The arguments of `crew_run`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewJob {
    pub role: String,
    pub instruction: String,
    #[serde(default)]
    pub files: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub enum Input {
    User(String),
    Run(NewJob),
    Continue,
    Cancel(JobId),
    CoordinatorDone,
    JobDone { job: JobId, changed: bool, finished: bool, waits_for: Vec<TaskId> },
    TaskEnded { task: TaskId },
    /// An agent began a turn by itself: the Coordinator, or the role of the job that `ready` names.
    Woke(Option<JobId>),
    Notice(String),
    Stop,
    MoreRounds(bool),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Coordinator(Turn),
    Job(JobId),
    AskRounds,
    /// Nothing to start now.
    Idle,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Turn {
    Message(Vec<String>),
    Results(Vec<JobId>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Job {
    spec: NewJob,
    /// Queued by the flow itself, for a role that runs after changes.
    check: bool,
    changed: bool,
    /// Tasks the job still waits for, and those that ended since it last ran.
    waits: BTreeSet<TaskId>,
    ended: Vec<TaskId>,
}

impl Job {
    fn new(spec: NewJob, check: bool) -> Self {
        Job { spec, check, changed: false, waits: BTreeSet::new(), ended: Vec::new() }
    }
}

/// The one running item.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Slot {
    /// `None` is the Coordinator.
    job: Option<JobId>,
    /// Stopped or cancelled: it only holds the slot until it ends.
    dropped: bool,
}

/// The rules:
/// - One item runs at a time. A user message waits for it and then goes before everything else.
/// - A message that finds open jobs, waiting ones too, or pending checks puts them on hold until
///   `Run` or `Continue`.
/// - Checks are queued when no job is queued or waiting and a finished job has changed files. A
///   job's changes count over all its runs; a check's own changes and the Coordinator's do not.
///   A new job drops the checks that did not start, so they run after it.
/// - Results go to the Coordinator together, when no job is open. Each such message ends a round.
///   After three, frag asks before the first job of the next one; no only drops the queued jobs.
/// - A job that waits for tasks runs again, first in the queue, when the last of them ended.
/// - `Stop` drops jobs, checks, undelivered results and the messages waiting then, and starts the
///   rounds over. Notices and messages that come later stay.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Flow {
    after_changes: Vec<String>,
    /// Open jobs: queued, running or waiting.
    jobs: BTreeMap<JobId, Job>,
    queue: VecDeque<JobId>,
    running: Option<Slot>,
    messages: Vec<String>,
    notices: Vec<String>,
    results: Vec<JobId>,
    /// Tasks that ended while a job ran, which may turn out to wait for them.
    early: BTreeSet<TaskId>,
    held: bool,
    /// Finished changes that no check has seen.
    unchecked: bool,
    rounds: u32,
    /// The question about a further round is open.
    asking: bool,
    last_id: JobId,
}

impl Flow {
    /// `after_changes` names the roles that run after changes, in order.
    pub fn new(after_changes: Vec<String>) -> Self {
        Flow {
            after_changes,
            jobs: BTreeMap::new(),
            queue: VecDeque::new(),
            running: None,
            messages: Vec::new(),
            notices: Vec::new(),
            results: Vec::new(),
            early: BTreeSet::new(),
            held: false,
            unchecked: false,
            rounds: 0,
            asking: false,
            last_id: 0,
        }
    }

    /// Takes one event. Returns the id of the job that `Run` added; an input that does not fit
    /// the current state is an error and changes nothing.
    pub fn apply(&mut self, input: Input) -> Result<Option<JobId>> {
        match input {
            Input::User(text) => {
                self.messages.push(text);
                self.rounds = 0;
                self.asking = false;
            }
            Input::Run(spec) => return self.run(spec).map(Some),
            Input::Continue => self.held = false,
            Input::Cancel(id) => self.cancel(id)?,
            Input::CoordinatorDone => {
                if !matches!(self.running, Some(Slot { job: None, .. })) {
                    bail!("the Coordinator is not running");
                }
                self.running = None;
                self.release_empty_hold();
            }
            Input::JobDone { job, changed, finished, waits_for } => {
                self.job_done(job, changed, finished, waits_for)?
            }
            Input::TaskEnded { task } => self.task_ended(task),
            Input::Woke(job) => self.woke(job)?,
            Input::Notice(text) => self.notices.push(text),
            Input::Stop => self.stop(),
            Input::MoreRounds(more) => {
                if !self.asking {
                    bail!("no question about more rounds is open");
                }
                self.asking = false;
                if more {
                    self.rounds = 0;
                } else {
                    self.drop_queue();
                }
            }
        }
        Ok(None)
    }

    /// What to start now. A returned turn or job counts as running.
    #[allow(clippy::should_implement_trait)] // no iterator: each call starts something
    pub fn next(&mut self) -> Action {
        if self.running.is_some() {
            return Action::Idle;
        }
        if !self.messages.is_empty() {
            self.held = !self.jobs.is_empty() || self.unchecked;
            let mut texts = std::mem::take(&mut self.messages);
            texts.append(&mut self.notices);
            self.running = Some(Slot { job: None, dropped: false });
            return Action::Coordinator(Turn::Message(texts));
        }
        if self.held {
            return Action::Idle;
        }
        if self.unchecked && self.jobs.is_empty() {
            self.queue_checks();
        }
        // Results only go out when no job is open, so this is the first job of its round.
        if !self.queue.is_empty() && self.rounds >= ROUNDS {
            self.asking = true;
            return Action::AskRounds;
        }
        if let Some(id) = self.queue.pop_front() {
            self.running = Some(Slot { job: Some(id), dropped: false });
            return Action::Job(id);
        }
        if !self.batch_done() {
            return Action::Idle;
        }
        self.rounds += 1;
        self.running = Some(Slot { job: None, dropped: false });
        Action::Coordinator(Turn::Results(std::mem::take(&mut self.results)))
    }

    /// The Coordinator gets a turn without a message of the user, once there is nothing else to start. It counts like a message.
    pub fn again(&mut self) -> Option<Turn> {
        if self.running.is_some() || self.goes_on() { return None; }
        self.held = !self.jobs.is_empty() || self.unchecked;
        self.rounds = 0;
        self.running = Some(Slot { job: None, dropped: false });
        Some(Turn::Message(std::mem::take(&mut self.notices)))
    }

    /// Whether a message holds jobs or checks until the Coordinator lets them go on.
    pub fn holds(&self) -> bool { self.held }

    /// Whether the question about a further round is open.
    pub fn asks(&self) -> bool { self.asking }

    /// Whether there is something to start now.
    pub fn goes_on(&self) -> bool { self.clone().next() != Action::Idle }

    /// An open job. A check has no instruction and no files of its own.
    pub fn job(&self, id: JobId) -> Option<&NewJob> {
        self.jobs.get(&id).map(|j| &j.spec)
    }

    /// The open jobs in the order they were given.
    pub fn open(&self) -> impl Iterator<Item = (JobId, &NewJob)> {
        self.jobs.iter().map(|(id, job)| (*id, &job.spec))
    }

    /// The tasks that open jobs wait for, with their jobs.
    pub fn waits(&self) -> Vec<(JobId, TaskId)> {
        self.jobs.iter().flat_map(|(id, job)| job.waits.iter().map(|task| (*id, task.clone()))).collect()
    }

    /// What runs now: a job, or the Coordinator (`None`).
    pub fn running(&self) -> Option<Option<JobId>> {
        self.running.as_ref().map(|slot| slot.job)
    }

    /// Whether the running item was stopped or cancelled, and only has to end.
    pub fn stopped(&self) -> bool {
        self.running.as_ref().is_some_and(|slot| slot.dropped)
    }

    /// The roles of the crew have changed.
    pub fn set_after_changes(&mut self, roles: Vec<String>) {
        self.after_changes = roles;
    }

    /// The tasks whose output the job runs again for; empty on its first run.
    pub fn ended_tasks(&self, id: JobId) -> &[TaskId] {
        self.jobs.get(&id).map_or(&[], |j| &j.ended)
    }

    /// The job that goes on next because the last task it waited for has ended.
    pub fn ready(&self) -> Option<JobId> {
        let id = *self.queue.front()?;
        let free = self.running.is_none() && !self.held && self.messages.is_empty();
        (free && self.jobs.get(&id).is_some_and(|job| !job.ended.is_empty())).then_some(id)
    }

    /// Rewrites the notices that nobody has heard yet. None drops one.
    pub fn change_notices(&mut self, change: impl Fn(String) -> Option<String>) { self.notices = std::mem::take(&mut self.notices).into_iter().filter_map(change).collect(); }

    /// The notices for a `Results` turn; a `Message` turn already holds them.
    pub fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notices)
    }

    fn run(&mut self, spec: NewJob) -> Result<JobId> {
        if !matches!(self.running, Some(Slot { job: None, dropped: false })) {
            bail!("only the running Coordinator assigns jobs");
        }
        let unstarted: Vec<JobId> = self.queue.iter().copied()
            .filter(|id| self.jobs.get(id).is_some_and(|j| j.check && j.ended.is_empty()))
            .collect();
        for id in &unstarted {
            self.jobs.remove(id);
        }
        self.queue.retain(|id| !unstarted.contains(id));
        self.unchecked |= !unstarted.is_empty();
        self.held = false;
        Ok(self.add(spec, false))
    }

    fn add(&mut self, spec: NewJob, check: bool) -> JobId {
        self.last_id += 1;
        self.jobs.insert(self.last_id, Job::new(spec, check));
        self.queue.push_back(self.last_id);
        self.last_id
    }

    fn queue_checks(&mut self) {
        self.unchecked = false;
        for role in self.after_changes.clone() {
            self.add(NewJob { role, instruction: String::new(), files: Vec::new() }, true);
        }
    }

    fn cancel(&mut self, id: JobId) -> Result<()> {
        if self.jobs.remove(&id).is_none() {
            bail!("no open job {id}");
        }
        self.queue.retain(|q| *q != id);
        self.asking &= !self.queue.is_empty();
        if let Some(slot) = &mut self.running
            && slot.job == Some(id)
        {
            slot.dropped = true;
        }
        self.release_empty_hold();
        Ok(())
    }

    fn job_done(&mut self, id: JobId, changed: bool, finished: bool, waits_for: Vec<TaskId>) -> Result<()> {
        let dropped = match &self.running {
            Some(slot) if slot.job == Some(id) => slot.dropped,
            _ => bail!("job {id} is not running"),
        };
        self.running = None;
        let early = std::mem::take(&mut self.early);
        let Some(job) = self.jobs.get_mut(&id).filter(|_| !dropped) else {
            return Ok(());
        };
        job.changed |= changed;
        if !waits_for.is_empty() {
            let (ended, waits): (BTreeSet<_>, BTreeSet<_>) =
                waits_for.into_iter().partition(|t| early.contains(t));
            job.ended = ended.into_iter().collect();
            job.waits = waits;
            if job.waits.is_empty() {
                self.queue.push_front(id);
            }
            return Ok(());
        }
        self.unchecked |= finished && job.changed && !job.check && !self.after_changes.is_empty();
        self.jobs.remove(&id);
        self.results.push(id);
        Ok(())
    }

    fn task_ended(&mut self, task: TaskId) {
        for (&id, job) in self.jobs.iter_mut().rev() {
            if job.waits.remove(&task) {
                job.ended.push(task.clone());
                if job.waits.is_empty() {
                    self.queue.push_front(id);
                }
            }
        }
        if self.running.as_ref().is_some_and(|s| s.job.is_some()) {
            self.early.insert(task);
        }
    }

    fn woke(&mut self, id: Option<JobId>) -> Result<()> {
        if self.running.is_some() {
            bail!("another item runs");
        }
        if let Some(id) = id {
            if self.ready() != Some(id) {
                bail!("job {id} is not ready");
            }
            self.queue.pop_front();
        }
        self.running = Some(Slot { job: id, dropped: false });
        Ok(())
    }

    fn stop(&mut self) {
        self.jobs.clear();
        self.queue.clear();
        self.results.clear();
        self.messages.clear();
        self.rounds = 0;
        self.asking = false;
        self.early.clear();
        self.held = false;
        self.unchecked = false;
        if let Some(slot) = &mut self.running {
            slot.dropped = true;
        }
    }

    fn drop_queue(&mut self) {
        for id in self.queue.drain(..) {
            self.jobs.remove(&id);
        }
    }

    /// Results wait for the Coordinator and no job is open.
    fn batch_done(&self) -> bool {
        self.running.is_none() && self.jobs.is_empty() && !self.unchecked && !self.results.is_empty()
    }

    /// A hold with nothing left to hold must not stop a later job.
    fn release_empty_hold(&mut self) {
        self.held &= !self.jobs.is_empty() || self.unchecked;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flow() -> Flow {
        Flow::new(vec!["tester".into(), "reviewer".into()])
    }

    fn job(role: &str) -> NewJob {
        NewJob { role: role.into(), instruction: "do it".into(), files: vec![] }
    }

    fn say(f: &mut Flow, text: &str) {
        f.apply(Input::User(text.into())).unwrap();
    }

    fn run(f: &mut Flow, role: &str) -> JobId {
        f.apply(Input::Run(job(role))).unwrap().unwrap()
    }

    fn end_turn(f: &mut Flow) {
        f.apply(Input::CoordinatorDone).unwrap();
    }

    fn done(f: &mut Flow, id: JobId, changed: bool, finished: bool, waits: &[&str]) {
        let waits_for = waits.iter().map(|t| t.to_string()).collect();
        f.apply(Input::JobDone { job: id, changed, finished, waits_for }).unwrap();
    }

    fn ended(f: &mut Flow, task: &str) {
        f.apply(Input::TaskEnded { task: task.into() }).unwrap();
    }

    fn next_job(f: &mut Flow) -> (JobId, String) {
        match f.next() {
            Action::Job(id) => (id, f.job(id).unwrap().role.clone()),
            other => panic!("expected a job, got {other:?}"),
        }
    }

    /// The user writes and the Coordinator starts its turn.
    fn start(f: &mut Flow, text: &str) {
        say(f, text);
        assert_eq!(f.next(), Action::Coordinator(Turn::Message(vec![text.into()])));
    }

    fn results(f: &mut Flow) -> Vec<JobId> {
        match f.next() {
            Action::Coordinator(Turn::Results(ids)) => ids,
            other => panic!("expected results, got {other:?}"),
        }
    }

    #[test]
    fn small_thing_needs_no_job() {
        let mut f = flow();
        start(&mut f, "hi");
        assert_eq!(f.next(), Action::Idle);
        end_turn(&mut f);
        assert_eq!(f.next(), Action::Idle);
    }

    #[test]
    fn the_coordinator_goes_on_without_a_message() {
        let mut f = flow();
        start(&mut f, "build");
        assert!(f.again().is_none(), "it still works");
        let a = run(&mut f, "executor");
        end_turn(&mut f);
        assert!(f.again().is_none(), "a job comes first");
        assert_eq!(next_job(&mut f).0, a);
        done(&mut f, a, false, true, &[]);
        assert!(f.again().is_none(), "its result too");
        assert_eq!(results(&mut f), [a]);
        end_turn(&mut f);
        f.apply(Input::Notice("n".into())).unwrap();
        assert_eq!(f.again(), Some(Turn::Message(vec!["n".into()])));
        assert_eq!(f.running(), Some(None));
        // Its rounds count from here.
        for _ in 0..ROUNDS {
            let id = run(&mut f, "executor");
            end_turn(&mut f);
            assert_eq!(next_job(&mut f).0, id);
            done(&mut f, id, false, true, &[]);
            results(&mut f);
        }
        run(&mut f, "executor");
        end_turn(&mut f);
        assert_eq!(f.next(), Action::AskRounds);
        assert!(f.asks());
    }

    #[test]
    fn results_come_in_one_message() {
        let mut f = flow();
        start(&mut f, "build");
        let a = run(&mut f, "executor");
        let b = run(&mut f, "executor");
        assert_eq!(f.next(), Action::Idle);
        end_turn(&mut f);
        for id in [a, b] {
            assert_eq!(next_job(&mut f).0, id);
            done(&mut f, id, true, true, &[]);
        }
        let (t, role) = next_job(&mut f);
        assert_eq!(role, "tester");
        // A check's own files start no further checks.
        done(&mut f, t, true, true, &[]);
        let (r, role) = next_job(&mut f);
        assert_eq!(role, "reviewer");
        done(&mut f, r, false, true, &[]);
        assert_eq!(results(&mut f), vec![a, b, t, r]);
        end_turn(&mut f);
        assert_eq!(f.next(), Action::Idle);
    }

    #[test]
    fn checks_run_only_after_changes() {
        let mut f = flow();
        start(&mut f, "look");
        let a = run(&mut f, "planner");
        end_turn(&mut f);
        next_job(&mut f);
        done(&mut f, a, false, true, &[]);
        assert_eq!(results(&mut f), vec![a]);
    }

    #[test]
    fn unfinished_change_is_not_checked() {
        let mut f = flow();
        start(&mut f, "build");
        let a = run(&mut f, "executor");
        end_turn(&mut f);
        next_job(&mut f);
        done(&mut f, a, true, false, &[]);
        assert_eq!(results(&mut f), vec![a]);
    }

    #[test]
    fn user_message_holds_the_queue() {
        let mut f = flow();
        start(&mut f, "build");
        let a = run(&mut f, "executor");
        let b = run(&mut f, "executor");
        end_turn(&mut f);
        next_job(&mut f);
        say(&mut f, "wait");
        assert_eq!(f.next(), Action::Idle);
        done(&mut f, a, false, true, &[]);
        assert_eq!(f.next(), Action::Coordinator(Turn::Message(vec!["wait".into()])));
        end_turn(&mut f);
        assert_eq!(f.next(), Action::Idle);
        f.apply(Input::Continue).unwrap();
        assert_eq!(next_job(&mut f).0, b);
        done(&mut f, b, false, true, &[]);
        assert_eq!(results(&mut f), vec![a, b]);
    }

    #[test]
    fn a_new_job_releases_the_hold_and_is_checked_with_the_rest() {
        let mut f = flow();
        start(&mut f, "build");
        let a = run(&mut f, "executor");
        end_turn(&mut f);
        next_job(&mut f);
        done(&mut f, a, true, true, &[]);
        let (t, _) = next_job(&mut f);
        done(&mut f, t, false, true, &[]);
        // The reviewer still waits when the user writes.
        say(&mut f, "also docs");
        assert!(matches!(f.next(), Action::Coordinator(Turn::Message(_))));
        let b = run(&mut f, "executor");
        end_turn(&mut f);
        assert_eq!(next_job(&mut f).0, b);
        done(&mut f, b, false, true, &[]);
        for role in ["tester", "reviewer"] {
            let (id, got) = next_job(&mut f);
            assert_eq!(got, role);
            done(&mut f, id, false, true, &[]);
        }
        assert_eq!(results(&mut f).len(), 5);
    }

    #[test]
    fn stop_empties_the_queue() {
        let mut f = flow();
        start(&mut f, "build");
        let a = run(&mut f, "executor");
        run(&mut f, "executor");
        end_turn(&mut f);
        next_job(&mut f);
        f.apply(Input::Stop).unwrap();
        // The interrupted turn still holds the slot until it ends.
        say(&mut f, "again");
        assert_eq!(f.next(), Action::Idle);
        done(&mut f, a, true, true, &[]);
        assert_eq!(f.next(), Action::Coordinator(Turn::Message(vec!["again".into()])));
        end_turn(&mut f);
        assert_eq!(f.next(), Action::Idle);
    }

    #[test]
    fn a_stopped_coordinator_assigns_nothing() {
        let mut f = flow();
        start(&mut f, "build");
        f.apply(Input::Stop).unwrap();
        assert!(f.apply(Input::Run(job("executor"))).is_err());
        end_turn(&mut f);
        assert_eq!(f.next(), Action::Idle);
    }

    #[test]
    fn a_cancelled_job_leaves_no_result() {
        let mut f = flow();
        start(&mut f, "build");
        let a = run(&mut f, "executor");
        let b = run(&mut f, "executor");
        end_turn(&mut f);
        next_job(&mut f);
        f.apply(Input::Cancel(a)).unwrap();
        ended(&mut f, "server");
        done(&mut f, a, true, true, &["server"]);
        assert_eq!(next_job(&mut f).0, b);
        done(&mut f, b, false, true, &[]);
        assert_eq!(results(&mut f), vec![b]);
        assert!(f.apply(Input::Cancel(a)).is_err());
    }

    #[test]
    fn inputs_out_of_turn_are_refused() {
        let mut f = flow();
        assert!(f.apply(Input::Run(job("executor"))).is_err());
        assert!(f.apply(Input::CoordinatorDone).is_err());
        assert!(f.apply(Input::MoreRounds(true)).is_err());
        let done = Input::JobDone { job: 1, changed: false, finished: true, waits_for: vec![] };
        assert!(f.apply(done).is_err());
    }

    fn round(f: &mut Flow) {
        let a = run(f, "executor");
        end_turn(f);
        assert_eq!(next_job(f).0, a);
        done(f, a, false, true, &[]);
    }

    #[test]
    fn fourth_round_asks() {
        let mut f = flow();
        start(&mut f, "build");
        for _ in 0..3 {
            round(&mut f);
            results(&mut f);
        }
        // Asked before the first job of the fourth round, and only then answerable.
        let a = run(&mut f, "executor");
        end_turn(&mut f);
        assert!(f.apply(Input::MoreRounds(true)).is_err());
        assert_eq!(f.next(), Action::AskRounds);
        assert_eq!(f.next(), Action::AskRounds);
        f.apply(Input::MoreRounds(true)).unwrap();
        assert!(f.apply(Input::MoreRounds(true)).is_err());
        assert_eq!(next_job(&mut f).0, a);
        done(&mut f, a, false, true, &[]);
        results(&mut f);
        for _ in 0..2 {
            round(&mut f);
            results(&mut f);
        }
        let b = run(&mut f, "executor");
        end_turn(&mut f);
        assert_eq!(f.next(), Action::AskRounds);
        f.apply(Input::MoreRounds(false)).unwrap();
        assert_eq!(f.next(), Action::Idle);
        assert!(f.job(b).is_none());
    }

    #[test]
    fn a_new_user_message_resets_the_rounds() {
        let mut f = flow();
        start(&mut f, "build");
        for _ in 0..3 {
            round(&mut f);
            results(&mut f);
        }
        let a = run(&mut f, "executor");
        end_turn(&mut f);
        assert_eq!(f.next(), Action::AskRounds);
        // The message answers the question; the queued job is on hold like any other.
        start(&mut f, "more");
        assert!(f.apply(Input::MoreRounds(true)).is_err());
        end_turn(&mut f);
        assert_eq!(f.next(), Action::Idle);
        f.apply(Input::Continue).unwrap();
        assert_eq!(next_job(&mut f).0, a);
    }

    #[test]
    fn stop_drops_waiting_messages() {
        // Queued during a job.
        let mut f = flow();
        start(&mut f, "build");
        let a = run(&mut f, "executor");
        end_turn(&mut f);
        next_job(&mut f);
        say(&mut f, "also Y");
        f.apply(Input::Stop).unwrap();
        done(&mut f, a, false, true, &[]);
        assert_eq!(f.next(), Action::Idle);

        // Queued during a Coordinator turn; a later one starts clean.
        start(&mut f, "a");
        say(&mut f, "b");
        f.apply(Input::Stop).unwrap();
        say(&mut f, "c");
        end_turn(&mut f);
        assert_eq!(f.next(), Action::Coordinator(Turn::Message(vec!["c".into()])));
    }

    #[test]
    fn a_message_holds_a_waiting_job() {
        let mut f = flow();
        start(&mut f, "build");
        let a = run(&mut f, "executor");
        end_turn(&mut f);
        next_job(&mut f);
        done(&mut f, a, false, false, &["t1"]);
        start(&mut f, "wait");
        end_turn(&mut f);
        ended(&mut f, "t1");
        assert_eq!(f.next(), Action::Idle);
        f.apply(Input::Continue).unwrap();
        assert_eq!(next_job(&mut f).0, a);

        // Cancelling the queued sibling leaves the hold on the waiting job.
        let mut f = flow();
        start(&mut f, "build");
        let a = run(&mut f, "executor");
        let b = run(&mut f, "executor");
        end_turn(&mut f);
        next_job(&mut f);
        done(&mut f, a, false, false, &["t1"]);
        start(&mut f, "wait");
        end_turn(&mut f);
        f.apply(Input::Cancel(b)).unwrap();
        ended(&mut f, "t1");
        assert_eq!(f.next(), Action::Idle);
        f.apply(Input::Continue).unwrap();
        assert_eq!(next_job(&mut f).0, a);
    }

    #[test]
    fn job_waits_for_its_task() {
        for order in [["t1", "t2"], ["t2", "t1"]] {
            let mut f = flow();
            start(&mut f, "build");
            let a = run(&mut f, "executor");
            let b = run(&mut f, "planner");
            end_turn(&mut f);
            next_job(&mut f);
            done(&mut f, a, true, false, &["t1", "t2"]);
            assert_eq!(next_job(&mut f).0, b);
            done(&mut f, b, false, true, &[]);
            // No checks and no results while a job is open.
            assert_eq!(f.next(), Action::Idle);
            ended(&mut f, order[0]);
            assert_eq!(f.next(), Action::Idle);
            ended(&mut f, order[1]);
            assert_eq!(next_job(&mut f).0, a);
            assert_eq!(f.ended_tasks(a), order.map(String::from));
            // The change of the first part is checked, though the second changed nothing.
            done(&mut f, a, false, true, &[]);
            for role in ["tester", "reviewer"] {
                let (id, got) = next_job(&mut f);
                assert_eq!(got, role);
                done(&mut f, id, false, true, &[]);
            }
            assert_eq!(results(&mut f).len(), 4);
        }

        // A task named twice is one task.
        let mut f = flow();
        start(&mut f, "build");
        let a = run(&mut f, "executor");
        end_turn(&mut f);
        next_job(&mut f);
        ended(&mut f, "t");
        done(&mut f, a, false, false, &["t", "t"]);
        assert_eq!(f.ended_tasks(a), ["t"]);

        // A task that ends before its job reports it.
        let mut f = flow();
        start(&mut f, "build");
        let a = run(&mut f, "executor");
        end_turn(&mut f);
        next_job(&mut f);
        ended(&mut f, "t");
        done(&mut f, a, false, false, &["t"]);
        assert_eq!(next_job(&mut f).0, a);

        // A task that ends after Stop starts nothing.
        done(&mut f, a, false, false, &["late"]);
        f.apply(Input::Stop).unwrap();
        ended(&mut f, "late");
        assert_eq!(f.next(), Action::Idle);
    }

    #[test]
    fn other_tasks_start_no_turn() {
        let mut f = flow();
        f.apply(Input::Notice("npm run dev failed".into())).unwrap();
        ended(&mut f, "unknown");
        assert_eq!(f.next(), Action::Idle);
        say(&mut f, "hi");
        let expected = vec!["hi".to_string(), "npm run dev failed".to_string()];
        assert_eq!(f.next(), Action::Coordinator(Turn::Message(expected)));
        let a = run(&mut f, "planner");
        end_turn(&mut f);
        next_job(&mut f);
        f.apply(Input::Notice("server ended".into())).unwrap();
        done(&mut f, a, false, true, &[]);
        results(&mut f);
        assert_eq!(f.take_notices(), ["server ended"]);
        assert!(f.take_notices().is_empty());
    }

    #[test]
    fn coordinator_changes_start_no_checks() {
        // The Coordinator's own edits are no input of the flow.
        let mut f = flow();
        start(&mut f, "fix the typo");
        end_turn(&mut f);
        assert_eq!(f.next(), Action::Idle);
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// What the runner and the user see of the flow.
    #[derive(Default)]
    struct World {
        running: Option<Option<JobId>>,
        jobs: Vec<JobId>,
        /// Jobs assigned or started that did not end.
        open: BTreeSet<JobId>,
        /// No Run has been accepted since the last Stop.
        stopped: bool,
        /// A message found open jobs; no Run or Continue came since.
        held: bool,
        sent: u32,
        /// Messages up to this number were sent before a Stop.
        dead: u32,
        /// Rounds of jobs since the last user message or yes to the question.
        rounds: u32,
        in_round: bool,
        asked: bool,
    }

    impl World {
        fn apply(&mut self, f: &mut Flow, mut input: Input) {
            if let Input::User(text) = &mut input {
                self.sent += 1;
                *text = self.sent.to_string();
            }
            let seen = input.clone();
            let Ok(new) = f.apply(input) else { return };
            match seen {
                Input::User(_) => {
                    self.rounds = self.in_round.into();
                    self.asked = false;
                }
                Input::Run(_) => {
                    let id = new.unwrap();
                    self.jobs.push(id);
                    self.open.insert(id);
                    self.stopped = false;
                    self.held = false;
                }
                Input::Continue => self.held = false,
                Input::Cancel(id) => {
                    self.open.remove(&id);
                    self.held &= !self.open.is_empty();
                }
                Input::CoordinatorDone => {
                    assert_eq!(self.running, Some(None));
                    self.running = None;
                }
                Input::JobDone { job, waits_for, .. } => {
                    assert_eq!(self.running, Some(Some(job)));
                    self.running = None;
                    if waits_for.is_empty() {
                        self.open.remove(&job);
                    }
                }
                Input::Stop => {
                    self.open.clear();
                    self.stopped = true;
                    self.held = false;
                    self.dead = self.sent;
                    self.rounds = 0;
                    self.in_round = false;
                    self.asked = false;
                }
                Input::MoreRounds(more) => {
                    assert!(self.asked, "an answer without a question");
                    self.asked = false;
                    if more {
                        self.rounds = 0;
                    }
                }
                Input::Woke(job) => {
                    assert_eq!(self.running, None, "two running items");
                    assert!(job.is_none_or(|id| self.open.contains(&id)), "a job that is not open woke");
                    self.running = Some(job);
                }
                Input::TaskEnded { .. } | Input::Notice(_) => {}
            }
        }

        fn next(&mut self, f: &mut Flow) -> Action {
            let action = f.next();
            match &action {
                Action::Coordinator(turn) => {
                    assert_eq!(self.running, None, "two running items");
                    self.running = Some(None);
                    match turn {
                        Turn::Message(texts) => {
                            for n in texts.iter().filter_map(|t| t.parse::<u32>().ok()) {
                                assert!(n > self.dead, "a turn for a message older than Stop");
                            }
                            self.held = !self.open.is_empty();
                        }
                        Turn::Results(_) => self.in_round = false,
                    }
                }
                Action::Job(id) => {
                    assert_eq!(self.running, None, "two running items");
                    assert!(!self.stopped, "a job after Stop without a new Run");
                    assert!(!self.held, "a held job starts");
                    if !self.in_round {
                        self.in_round = true;
                        self.rounds += 1;
                        assert!(self.rounds <= ROUNDS, "a fourth round without a question");
                    }
                    self.running = Some(Some(*id));
                    self.open.insert(*id);
                }
                Action::AskRounds => {
                    assert_eq!(self.running, None);
                    assert!(!self.in_round, "the question comes after the round's jobs");
                    self.asked = true;
                }
                Action::Idle => {}
            }
            action
        }
    }

    #[test]
    fn random_inputs_keep_the_flow_sound() {
        let tasks = ["t0", "t1", "t2"];
        for seed in 1..=2000u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let mut f = flow();
            let mut w = World::default();
            for _ in 0..120 {
                let any = |rng: &mut Rng, ids: &[JobId]| match ids.len() {
                    0 => 0,
                    n => ids[rng.below(n as u64) as usize],
                };
                let input = match rng.below(20) {
                    0 => Input::User("u".into()),
                    1..=3 => Input::Run(job("executor")),
                    4 => Input::Continue,
                    5 => Input::Cancel(any(&mut rng, &w.jobs)),
                    6 => Input::TaskEnded { task: tasks[rng.below(3) as usize].into() },
                    7 => Input::Notice("n".into()),
                    8 if rng.below(3) == 0 => Input::Stop,
                    9 => Input::MoreRounds(rng.below(4) > 0),
                    15 if w.running.is_none() => {
                        if f.again().is_some() { w.running = Some(None); }
                        continue;
                    }
                    14 => Input::Woke((rng.below(3) > 0).then(|| any(&mut rng, &w.jobs))),
                    10..=13 => match w.running {
                        Some(Some(job)) => Input::JobDone {
                            job,
                            changed: rng.below(2) == 0,
                            finished: rng.below(4) > 0,
                            waits_for: match rng.below(5) {
                                0 => vec![tasks[rng.below(3) as usize].into()],
                                _ => vec![],
                            },
                        },
                        _ => Input::CoordinatorDone,
                    },
                    _ => {
                        if let Action::Job(id) = w.next(&mut f) {
                            w.jobs.push(id);
                        }
                        continue;
                    }
                };
                w.apply(&mut f, input);
                // The runner stores the flow between events.
                f = serde_json::from_str(&serde_json::to_string(&f).unwrap()).unwrap();
            }

            // With no new messages or jobs it comes to rest.
            let mut steps = 0;
            loop {
                steps += 1;
                assert!(steps < 500, "seed {seed} never ends");
                match w.running {
                    Some(None) => w.apply(&mut f, Input::CoordinatorDone),
                    Some(Some(job)) => {
                        let done = Input::JobDone { job, changed: false, finished: true, waits_for: vec![] };
                        w.apply(&mut f, done);
                    }
                    None => match w.next(&mut f) {
                        Action::AskRounds => w.apply(&mut f, Input::MoreRounds(true)),
                        Action::Idle => {
                            for task in tasks {
                                w.apply(&mut f, Input::TaskEnded { task: task.into() });
                            }
                            w.apply(&mut f, Input::Continue);
                            if w.next(&mut f) == Action::Idle {
                                break;
                            }
                        }
                        _ => {}
                    },
                }
            }
            assert!(f.jobs.is_empty() && f.results.is_empty(), "seed {seed} leaves work behind: {f:?}");
        }
    }

    #[test]
    fn the_flow_tells_what_is_open() {
        let mut f = flow();
        start(&mut f, "build");
        assert_eq!(f.running(), Some(None));
        let (a, b) = (run(&mut f, "executor"), run(&mut f, "planner"));
        end_turn(&mut f);
        assert_eq!(f.running(), None);
        assert_eq!(next_job(&mut f).0, a);
        assert_eq!(f.running(), Some(Some(a)));
        done(&mut f, a, true, false, &["build"]);
        assert_eq!(f.waits(), [(a, "build".into())]);
        assert_eq!(f.open().map(|(id, job)| (id, job.role.as_str())).collect::<Vec<_>>(), [(a, "executor"), (b, "planner")]);
        f.set_after_changes(vec!["reviewer".into()]);
        assert_eq!(next_job(&mut f).0, b);
        done(&mut f, b, false, true, &[]);
        ended(&mut f, "build");
        assert_eq!(next_job(&mut f).0, a);
        done(&mut f, a, false, true, &[]);
        assert_eq!(next_job(&mut f).1, "reviewer");
    }

    #[test]
    fn finishing_a_task_releases_every_waiter() {
        let mut f = flow();
        start(&mut f, "run both");
        let (a, b) = (run(&mut f, "executor"), run(&mut f, "executor"));
        end_turn(&mut f);
        assert_eq!(next_job(&mut f).0, a);
        done(&mut f, a, false, false, &["executor:task"]);
        assert_eq!(next_job(&mut f).0, b);
        done(&mut f, b, false, false, &["executor:task"]);
        ended(&mut f, "executor:task");
        assert!(f.waits().is_empty());
    }

    #[test]
    fn an_agent_that_begins_by_itself_takes_the_free_slot() {
        let mut f = flow();
        f.apply(Input::Woke(None)).unwrap();
        let (a, b) = (run(&mut f, "executor"), run(&mut f, "planner"));
        assert!(f.apply(Input::Woke(None)).is_err());
        end_turn(&mut f);
        assert_eq!(next_job(&mut f).0, a);
        done(&mut f, a, false, false, &["build"]);
        assert!(f.apply(Input::Woke(Some(b))).is_err(), "it does not wait");
        assert!(f.apply(Input::Woke(Some(a))).is_err(), "its task still runs");
        ended(&mut f, "build");
        f.apply(Input::Woke(Some(a))).unwrap();
        done(&mut f, a, false, true, &[]);
        assert_eq!(next_job(&mut f).0, b);
        assert!(!f.stopped());
        f.apply(Input::Stop).unwrap();
        assert!(f.stopped());
        done(&mut f, b, false, true, &[]);
        assert_eq!(f.next(), Action::Idle);
    }
}
