//! What takes time: used up quotas, agents that give no sign of life, and what was left when frag was killed.

use super::turns::{End, Item, quota_name};
use super::*;
use crate::crew::calls;
use crate::crew::db::{Card, Decision, JobState};
use crate::crew::flow::Input;
use crate::crew::report;

const MINUTE: i64 = 60_000;
/// After the reset, as the clocks differ.
const MARGIN: i64 = 30_000;
/// The longest wait when the time of the reset is over and the quota is still used up.
const LONGEST: i64 = 15 * MINUTE;
const SILENT: i64 = 10 * MINUTE;

pub(super) struct Limit {
    /// None: until the user says so.
    until: Option<i64>,
    card: i64,
}

impl Runner {
    pub(super) fn watch(&mut self) -> Result<bool> {
        let now = (self.clock)();
        // A computer that slept has not waited.
        let passed = (now - std::mem::replace(&mut self.looked, now)).clamp(0, MINUTE);
        if self.halted.is_some() { return Ok(false); }
        let due: Vec<String> = self.limits.iter().filter(|(_, limit)| limit.until.is_some_and(|until| until <= now)).map(|(role, _)| role.clone()).collect();
        for role in &due { self.lift(role, None)?; }
        let call = db::last_call(&self.store.conn, &self.session)?;
        let called = call != std::mem::replace(&mut self.last_call, call);
        let mut quiet = None;
        for (role, live) in &mut self.roles {
            let Some(turn) = &mut live.turn else { continue };
            let agy_command = self.def.roles[role].agent == AgentKind::Agy && !live.tasks.is_empty();
            turn.silent = if called || !turn.tools.is_empty() || !turn.requests.is_empty() || agy_command { 0 } else { turn.silent + passed };
            if turn.silent >= SILENT { quiet = Some(role.clone()); }
        }
        let Some(role) = quiet else { return Ok(!due.is_empty()) };
        self.pause()?;
        self.event(Entry::new(Kind::Notice, &format!("{role} gave no sign of life for 10 minutes, so frag paused the crew.")).role(&role))?;
        Ok(true)
    }

    /// Ends all processes. What they worked on goes on when the user says so.
    pub(super) fn pause(&mut self) -> Result<()> {
        self.halted = Some(State::Paused);
        self.after_commit(|this| this.close_all(|| End::Later("The crew was paused.".into())))
    }

    /// Ends all processes and their turns.
    pub(super) fn close_all(&mut self, end: impl Fn() -> End) -> Result<()> {
        for role in self.roles.keys().cloned().collect::<Vec<_>>() {
            self.close(&role)?;
            self.end_turn(&role, end())?;
        }
        Ok(())
    }

    /// Ends the running turns. The processes stay, with what they run in the background.
    pub(super) fn interrupt(&mut self) -> Result<()> {
        self.interrupt_turns(false)
    }

    pub(super) fn interrupt_turns(&mut self, leave_tasks: bool) -> Result<()> {
        for role in self.roles.keys().cloned().collect::<Vec<_>>() {
            if leave_tasks && self.stays(&role) { continue; }
            let live = self.live(&role);
            let (Some(_), Some(process)) = (&live.turn, &mut live.process) else { continue };
            if let Err(error) = process.driver.interrupt() {
                self.close(&role)?;
                self.end_turn(&role, End::Broken(format!("{error:#}")))?;
            }
        }
        Ok(())
    }

    /// Interrupting Antigravity would end its commands in the background too.
    fn stays(&mut self, role: &str) -> bool { self.agent(role) == AgentKind::Agy && !self.live(role).tasks.is_empty() }

    /// A message ends the pause: what was interrupted does not go on before the Coordinator has read it.
    pub(super) fn set_aside(&mut self) -> Result<()> {
        let Some(todo) = self.runtime.todo.take() else { return Ok(()) };
        if let Some(id) = todo.job {
            // Open again and the first of the queue, which every message holds.
            let task = format!("pause {id}");
            self.job_waits(id, vec![task.clone()], false)?;
            self.flow.apply(Input::TaskEnded { task })?;
            return Ok(());
        }
        let what = report::clip(todo.info["message"].as_str().unwrap_or_default(), 1_000);
        self.notice(&format!("The user paused your last turn, so it ended early. It was about this message: {what}"))?;
        self.flow.apply(Input::CoordinatorDone)?;
        Ok(())
    }

    /// The quota of a role is used up. Its work waits for the reset; that of the others goes on.
    pub(super) fn limit(&mut self, role: &str, resets_at: Option<i64>) -> Result<()> {
        let now = (self.clock)();
        let live = self.live(role);
        live.hits += 1;
        let hits = live.hits;
        let until = match resets_at.map(|at| at.saturating_mul(1000)) {
            Some(at) if at > now => Some(at + MARGIN),
            Some(_) => Some(MINUTE << (hits - 1).min(10)).filter(|wait| *wait <= LONGEST).map(|wait| now + wait),
            None => None,
        };
        let text = match until {
            Some(until) => format!("The quota of {role} is used up. frag goes on at {}. Try now?", crate::model::local_time(until)),
            None => format!("The quota of {role} is used up, and frag does not know until when. Try now?"),
        };
        let card = self.show(role, 0, &text, &Card::Quota { until, hits })?;
        self.limits.insert(role.into(), Limit { until, card });
        Ok(())
    }

    /// Ends the wait for a quota: the work goes on, or it is given up when the user says no.
    pub(super) fn lift(&mut self, role: &str, answer: Option<&Decision>) -> Result<()> {
        let Some(limit) = self.limits.remove(role) else { return Ok(()) };
        let give_up = matches!(answer, Some(Decision::Deny { .. }));
        self.settle(limit.card, answer, if give_up { "given up" } else { "tries again" })?;
        // The one that ends last goes first.
        for (id, task) in self.flow.waits().into_iter().rev() {
            if task != quota_name(id) || self.flow.job(id).is_none_or(|job| job.role != role) { continue; }
            if give_up { self.runtime.given_up.insert(id); }
            self.flow.apply(Input::TaskEnded { task })?;
        }
        if give_up && role == COORDINATOR && self.runtime.todo.take().is_some() {
            self.event(Entry::new(Kind::Error, "The Coordinator has no quota left. It did not answer.").role(role))?;
            self.flow.apply(Input::CoordinatorDone)?;
        }
        Ok(())
    }

    /// Ends what ran when frag was killed.
    pub(super) fn recover(&mut self) -> Result<()> {
        self.atomic(Self::recover_waits)?;
        for event in db::open_turns(&self.store.conn, &self.session)? { self.recover_turn(&event)?; }
        Ok(())
    }

    fn recover_waits(&mut self) -> Result<()> {
        db::cancel_old(&self.store.conn, &self.session)?;
        calls::end_turn(&self.store, &self.session)?;
        for (id, role, card) in db::cards(&self.store.conn, &self.session)? {
            match card {
                Card::Permission { .. } => self.settle(id, None, "withdrawn")?,
                Card::Quota { until, hits } => {
                    self.live(&role).hits = hits;
                    self.limits.insert(role, Limit { until, card: id });
                }
                Card::Rounds => {}
            }
        }
        for card in db::unconfirmed(&self.store.conn, &self.session)? {
            self.settle(card, None, "unknown outcome: frag ended before the agent confirmed the answer")?;
        }
        // Their processes are gone.
        self.runtime.coordinator_commands = None;
        self.recover_tasks()?;
        for (id, task) in self.flow.waits() {
            if task != quota_name(id) { self.flow.apply(Input::TaskEnded { task })?; }
        }
        Ok(())
    }

    fn recover_turn(&mut self, event: &db::Event) -> Result<()> {
        let role = event.role.clone().unwrap_or_default();
        let item = match self.flow.running() {
            _ if event.payload["own"] == true => Item::Own,
            Some(None) if role == COORDINATOR => Item::Lead,
            Some(Some(id)) if event.job == Some(id) => Item::Job(id),
            _ => Item::Own,
        };
        let seen = self.seen(&role, item)?;
        self.live(&role).turn = Some(Turn::new(event.id, item, Todo::again(event), seen));
        let why = "frag was stopped while it worked.".to_owned();
        // The recorder begins before the agent gets its text.
        let sent = self.recorder.open_turns().contains(&event.id);
        let command = event.payload.get("command").is_some();
        let later = !command && (item == Item::Lead || !sent || self.halted == Some(State::Paused));
        self.end_turn(&role, if later { End::Later(why) } else { End::Broken(why) })
    }

    /// The user stops everything: nothing that waits will run. The caller ends the running turns, except those that
    /// go on because of `leave_tasks`.
    pub(super) fn stop(&mut self, leave_tasks: bool) -> Result<()> {
        for message in db::waiting_messages(&self.store.conn, &self.session)? {
            self.event(Entry::new(Kind::NotSent, &message.text).parent(message.id))?;
        }
        let open: Vec<(JobId, String)> = self.flow.open()
            .map(|(id, job)| (id, format!("{id} {}: {}", job.role, report::clip(&report::flat(&job.instruction), 300)))).collect();
        self.flow.apply(Input::Stop)?;
        for (id, _) in &open { db::set_job(&self.store.conn, &self.session, *id, JobState::Stopped)?; }
        self.end_waits()?;
        if let Some(todo) = self.runtime.todo.take() {
            self.flow.apply(match todo.job {
                Some(job) => Input::JobDone { job, changed: false, finished: false, waits_for: Vec::new() },
                None => Input::CoordinatorDone,
            })?;
        }
        if !open.is_empty() {
            let jobs = open.into_iter().map(|(_, job)| job).collect::<Vec<_>>().join("\n- ");
            self.flow.apply(Input::Notice(format!("The user stopped the crew. These jobs did not end:\n- {jobs}")))?;
        }
        self.halted = None;
        self.end_requests(leave_tasks)
    }

    /// No answer counts for a stopped turn any more. An agent that is not interrupted is told so.
    fn end_requests(&mut self, leave_tasks: bool) -> Result<()> {
        for role in self.roles.keys().cloned().collect::<Vec<_>>() {
            let told = leave_tasks && self.stays(&role);
            let Some(turn) = self.live(&role).turn.as_mut().filter(|turn| turn.item != Some(Item::Own)) else { continue };
            for (id, open) in std::mem::take(&mut turn.requests) {
                if told { self.refuse_stopped(&role, &id, &open)?; }
                self.withdraw(&open)?;
            }
        }
        Ok(())
    }

    /// Withdraws the questions about quotas and rounds.
    fn end_waits(&mut self) -> Result<()> {
        self.limits.clear();
        self.runtime.given_up.clear();
        for (id, _, card) in db::cards(&self.store.conn, &self.session)? {
            if !matches!(card, Card::Permission { .. }) { self.settle(id, None, "withdrawn")?; }
        }
        Ok(())
    }
}
