//! What takes time: used up quotas, agents that give no sign of life, and what was left when frag was killed.

use super::events::STOP_LIMIT;
use super::turns::{End, Item, quota_name};
use super::*;
use crate::crew::calls;
use crate::crew::db::{Card, Decision};
use crate::crew::flow::Input;
use crate::crew::queue::Held;
use crate::crew::report;
use anyhow::Context;
use std::time::Instant;

const MINUTE: i64 = 60_000;
/// After the reset, as the clocks differ.
const MARGIN: i64 = 30_000;
/// The longest wait when the time of the reset is over and the quota is still used up.
const LONGEST: i64 = 15 * MINUTE;
const SILENT: i64 = 10 * MINUTE;

fn paused() -> End { End::Later("The work was paused.".into()) }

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
        let due: Vec<_> = self.limits.iter().filter(|(_, limit)| limit.until.is_some_and(|until| until <= now)).map(|(key, _)| key.clone()).collect();
        for (role, agent) in &due { self.lift(role, *agent, None)?; }
        let call = db::last_call(&self.store.conn, &self.session)?;
        let called = call != std::mem::replace(&mut self.last_call, call);
        let mut quiet = None;
        for (role, live) in &mut self.roles {
            let Some(turn) = &mut live.turn else { continue };
            let agy_command = live.process.as_ref().is_some_and(|process| process.agent == AgentKind::Agy) && !live.tasks.is_empty();
            // A yes that the agent has not fetched yet keeps nobody waiting for the user, and its tool does not run.
            let untaken = turn.requests.values().filter(|open| open.is_answered()).count();
            let waits = turn.requests.len() > untaken || turn.tools.len() > untaken;
            turn.silent = if called || waits || agy_command { 0 } else { turn.silent + passed };
            // Beside other tools, too: an agent fetches a yes at once or never.
            let lost = turn.requests.values_mut().map(|open| open.waits(passed)).max().is_some_and(|waited| waited >= SILENT);
            if turn.silent >= SILENT || lost { quiet = Some(role.clone()); }
        }
        let Some(role) = quiet else { return Ok(!due.is_empty()) };
        self.pause()?;
        self.event(Entry::new(Kind::Notice, &format!("{} gave no sign of life for 10 minutes, so frag paused the {}.", self.def.called_first(&role), self.def.whole())).role(&role))?;
        Ok(true)
    }

    /// Ends all turns. What they worked on goes on when the user says so. A process with background tasks stays for them.
    pub(super) fn pause(&mut self) -> Result<()> {
        self.halted = Some(State::Paused);
        // A command of Antigravity is a part of its turn.
        let tasks: Vec<_> = self.running_tasks().into_iter().filter(|(role, ..)| self.agent(role) != AgentKind::Agy).collect();
        if !tasks.is_empty() {
            let text = format!("The {} is paused, but these background tasks go on: {}. What was interrupted goes on after they have ended.",
                self.def.whole(), self.task_names(&tasks));
            self.event(Entry::new(Kind::Notice, &text))?;
        }
        let stay: BTreeSet<String> = tasks.into_iter().map(|(role, ..)| role).collect();
        self.after_commit(move |this| {
            for role in this.roles.keys().cloned().collect::<Vec<_>>() {
                let stays = stay.contains(&role) && this.interrupt_agent(&role).is_ok();
                if !stays { this.close(&role)?; }
                this.end_turn(&role, paused())?;
            }
            Ok(())
        })
    }

    /// Ends all processes because frag's own ends. The interrupted work goes on when the user says so.
    pub(super) fn leave_all(&mut self) -> Result<()> {
        self.halted = Some(State::Paused);
        self.after_commit(|this| this.close_all(paused))
    }

    /// Ends all processes and their turns.
    pub(super) fn close_all(&mut self, end: impl Fn() -> End) -> Result<()> {
        let until = Instant::now() + STOP_LIMIT;
        for role in self.roles.keys().cloned().collect::<Vec<_>>() {
            self.close_until(&role, Some(until))?;
            self.end_turn(&role, end())?;
        }
        Ok(())
    }

    /// Ends the running turns. The processes stay, with what they run in the background.
    pub(super) fn interrupt(&mut self) -> Result<()> {
        for role in self.roles.keys().cloned().collect::<Vec<_>>() { self.interrupt_role(&role)?; }
        Ok(())
    }

    fn interrupt_agent(&mut self, role: &str) -> Result<()> {
        let live = self.live(role);
        let (Some(_), Some(process)) = (&live.turn, &mut live.process) else { return Ok(()) };
        process.driver.interrupt()
    }

    pub(super) fn interrupt_role(&mut self, role: &str) -> Result<()> {
        if let Err(error) = self.interrupt_agent(role) {
            self.close(role)?;
            self.end_turn(role, End::Broken(format!("{error:#}")))?;
        }
        Ok(())
    }

    /// A message ends the pause: what was interrupted does not go on before the Coordinator has read it.
    pub(super) fn set_aside(&mut self) -> Result<()> {
        // The Coordinator has not got it yet, so nothing was interrupted.
        if self.runtime.todo.as_ref().is_some_and(|todo| todo.job.is_none() && todo.why.is_none()) { return Ok(()); }
        let Some(todo) = self.runtime.todo.take() else { return Ok(()) };
        if let Some(id) = todo.job {
            if self.has_no_choice(id) { self.end_choice(id)?; }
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

    /// The quota of a role's agent is used up. What this agent would do waits for the reset; all else goes on.
    pub(super) fn limit(&mut self, role: &str, agent: AgentKind, resets_at: Option<i64>) -> Result<()> {
        let now = (self.clock)();
        let hits = self.live(role).hits.entry(agent).or_default();
        *hits += 1;
        let hits = *hits;
        let until = match resets_at.map(|at| at.saturating_mul(1000)) {
            Some(at) if at > now => Some(at + MARGIN),
            Some(_) => Some(MINUTE << (hits - 1).min(10)).filter(|wait| *wait <= LONGEST).map(|wait| now + wait),
            None => None,
        };
        let called = self.def.called(role);
        let who = if called == agent.name() { called } else { format!("{called} ({})", agent.name()) };
        let text = match until {
            Some(until) => format!("The quota of {who} is used up. frag goes on at {}. Try now?", crate::model::local_time(until)),
            None => format!("The quota of {who} is used up, and frag does not know until when. Try now?"),
        };
        let card = self.show(role, 0, &text, &Card::Quota { until, hits, agent: Some(agent) })?;
        self.limits.insert((role.into(), agent), Limit { until, card });
        Ok(())
    }

    /// The user's answer to the card of a used up quota.
    pub(super) fn quota_card(&mut self, card: i64, answer: &Decision) -> Result<()> {
        let (role, agent) = self.limits.iter().find(|(_, limit)| limit.card == card).map(|(key, _)| key.clone())
            .with_context(|| format!("no open question {card}"))?;
        self.lift(&role, agent, Some(answer))
    }

    /// Nothing needs this agent any more.
    pub(super) fn withdraw_limit(&mut self, role: &str, agent: AgentKind) -> Result<()> {
        self.limits.remove(&(role.to_owned(), agent)).map_or(Ok(()), |limit| self.settle(limit.card, None, "withdrawn"))
    }

    /// Ends all waits for the quotas of a role.
    pub(super) fn lift_all(&mut self, role: &str) -> Result<()> {
        let agents: Vec<_> = self.limits.keys().filter(|(name, _)| name == role).map(|(_, agent)| *agent).collect();
        for agent in agents { self.lift(role, agent, None)?; }
        Ok(())
    }

    /// Ends the wait for a quota: the work goes on, or it is given up when the user says no.
    pub(super) fn lift(&mut self, role: &str, agent: AgentKind, answer: Option<&Decision>) -> Result<()> {
        let Some(limit) = self.limits.remove(&(role.to_owned(), agent)) else { return Ok(()) };
        let give_up = matches!(answer, Some(Decision::Deny { .. }));
        self.settle(limit.card, answer, if give_up { "given up" } else { "tries again" })?;
        // The one that ends last goes first.
        for (id, task) in self.flow.waits().into_iter().rev() {
            if task != quota_name(id) || self.flow.job(id).is_none_or(|job| job.role != role) { continue; }
            // Another agent of this role can still have none.
            let needs = self.agent_for(role, Some(id));
            if self.is_limited(role, needs) { continue; }
            if give_up && needs == agent { self.runtime.given_up.insert(id); }
            self.flow.apply(Input::TaskEnded { task })?;
        }
        if give_up && role == COORDINATOR && self.runtime.todo.take().is_some() {
            self.event(Entry::new(Kind::Error, &format!("{} has no quota left. It did not answer.", self.def.lead_first())).role(role))?;
            self.flow.apply(Input::CoordinatorDone)?;
            self.runtime.queue.hold(Held::Failed);
            self.hold_goal(&format!("{} has no quota left", self.def.lead()))?;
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
                Card::Quota { until, hits, agent } => {
                    let agent = agent.unwrap_or(self.def.roles[&role].agent);
                    self.live(&role).hits.insert(agent, hits);
                    self.limits.insert((role, agent), Limit { until, card: id });
                }
                Card::Rounds | Card::Goal { .. } | Card::QuotaWarning { .. } => {}
            }
        }
        for card in db::unconfirmed(&self.store.conn, &self.session)? {
            self.settle(card, None, "unknown outcome: frag ended before the agent confirmed the answer")?;
        }
        // The previous host cannot answer these requests.
        self.runtime.coordinator_commands = None;
        for role in self.def.roles.keys().cloned().collect::<Vec<_>>() { self.not_added(&role); }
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
        if matches!(item, Item::Job(_)) && self.runtime.unsent_job == Some(event.id) {
            return self.end_turn(&role, End::Unsent);
        }
        // Older checkpoints have no dispatch marker. Once dispatch could have begun, do not repeat a job silently.
        let sent = self.recorder.open_turns().contains(&event.id);
        let why = if sent && matches!(item, Item::Job(_)) && !db::worked(&self.store.conn, &self.session, event.id)? {
            "frag was stopped during dispatch. Delivery to the agent is unconfirmed.".to_owned()
        } else { why };
        let command = event.payload.get("command").is_some();
        let later = !command && (item == Item::Lead || !sent || self.halted == Some(State::Paused));
        self.end_turn(&role, if later { End::Later(why) } else { End::Broken(why) })
    }

    /// The user stops everything: nothing that waits will run, also no message the Coordinator has not got yet. The
    /// caller ends the running turns.
    pub(super) fn stop(&mut self) -> Result<()> {
        self.hear_added()?;
        if db::asked(&self.store.conn, &self.session)? {
            self.event(Entry::new(Kind::Notice, &format!("The question of {} is dropped.", self.def.lead())).with(serde_json::json!({"closes": true})))?;
        }
        let mut from_queue = Vec::new();
        for message in db::waiting_messages(&self.store.conn, &self.session)? {
            self.event(Entry::new(Kind::NotSent, &message.text).parent(message.id))?;
            if let Some(at) = message.payload["written"].as_i64() { from_queue.push((message.text, at, message.payload)); }
        }
        let open: Vec<(JobId, String)> = self.flow.open()
            .map(|(id, job)| (id, format!("{id} {}: {}", job.role, report::clip(&report::flat(&job.instruction), 300)))).collect();
        self.flow.apply(Input::Stop)?;
        self.runtime.unheard = None;
        self.runtime.owes = false;
        for (id, _) in &open { self.drop_job(*id)?; }
        self.end_waits()?;
        if let Some(todo) = self.runtime.todo.take() {
            self.flow.apply(match todo.job {
                Some(job) => Input::JobDone { job, changed: false, finished: false, waits_for: Vec::new() },
                None => Input::CoordinatorDone,
            })?;
        }
        if !open.is_empty() {
            let jobs = open.into_iter().map(|(_, job)| job).collect::<Vec<_>>().join("\n- ");
            self.flow.apply(Input::Notice(format!("The user stopped the {}. These jobs did not end:\n- {jobs}", self.def.whole())))?;
        }
        self.halted = None;
        self.runtime.queue.stop();
        for (text, at, info) in from_queue.into_iter().rev() { self.runtime.queue.back(&text, at, info); }
        self.runtime.queue.hold(Held::Stopped);
        self.stop_further()?;
        self.end_requests()
    }

    /// No answer counts for a stopped turn any more.
    fn end_requests(&mut self) -> Result<()> {
        for role in self.roles.keys().cloned().collect::<Vec<_>>() {
            let Some(turn) = self.live(&role).turn.as_mut().filter(|turn| turn.item != Some(Item::Own)) else { continue };
            for open in std::mem::take(&mut turn.requests).into_values() { self.withdraw(&open)?; }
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
