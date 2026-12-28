//! Live quota checks gate a job before its first turn.

use super::*;
use crate::crew::db::{Card, Decision, JobState};
use crate::usage::{LiveQuota, QuotaWindow};
use std::sync::mpsc::{self, Receiver, TryRecvError};

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct JobQuota {
    pub alternate: Option<AgentKind>,
    pub native: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisional: Option<crate::crew::report::Report>,
    card: Option<i64>,
    pub until: Option<i64>,
}

pub(super) struct QuotaCheck {
    job: JobId,
    agent: AgentKind,
    result: Receiver<LiveQuota>,
}

impl Runner {
    /// The agent that the next turn of a role goes to, or that of one of its jobs.
    pub(super) fn agent_for(&self, role: &str, job: Option<JobId>) -> AgentKind { self.alternate(job).unwrap_or(self.def.roles[role].agent) }

    /// The job whose own agent a turn needs, if it is not that of the role.
    pub(super) fn alternate_job(&self, job: Option<JobId>) -> Option<JobId> { job.filter(|_| self.alternate(job).is_some()) }

    /// Whether the quota of this agent is used up for a role.
    pub(super) fn is_limited(&self, role: &str, agent: AgentKind) -> bool { self.limits.contains_key(&(role.to_owned(), agent)) }

    /// Whether what a role's process does by itself can be the next turn of this job, or of the Coordinator: it is the
    /// process that turn would go to, and nothing holds it.
    pub(super) fn can_take(&self, role: &str, job: Option<JobId>) -> bool {
        let agent = self.agent_for(role, job);
        let fits = |process: &Process| process.agent == agent && process.alternate_job == self.alternate_job(job);
        self.halted.is_none() && self.runtime.todo.is_none() && !self.is_limited(role, agent)
            && self.roles.get(role).is_some_and(|live| !live.restart && live.process.as_ref().is_some_and(fits))
            && job.is_none_or(|job| !self.runtime.given_up.contains(&job) && self.runtime.job_quota.get(&job)
                .is_some_and(|choice| choice.card.is_none() && choice.until.is_none_or(|until| until <= (self.clock)())))
    }

    /// Returns true while the job is gated, and whether a database step was made.
    pub(super) fn check_quota(&mut self, job: JobId, role: &str) -> Result<(bool, bool)> {
        if let Some(choice) = self.runtime.job_quota.get_mut(&job) {
            if choice.card.is_some() || choice.until.is_some_and(|until| until > (self.clock)()) { return Ok((true, false)); }
            choice.until = None;
            return Ok((false, false));
        }
        let agent = self.def.roles[role].agent;
        if self.quota_check.as_ref().is_none_or(|check| (check.job, check.agent) != (job, agent)) {
            let (send, result) = mpsc::channel();
            #[cfg(test)]
            let _ = send.send(self.test_quota.get(&agent).cloned().unwrap_or_default());
            #[cfg(not(test))]
            {
                let paths = self.paths.clone();
                self.after_commit(move |_| {
                    let _ = std::thread::Builder::new().name("crew quota".into()).spawn(move || {
                        let quota = Config::load(&paths).map(|cfg| crate::usage::fetch_live(&paths, &cfg, agent)).unwrap_or_default();
                        let _ = send.send(quota);
                    });
                    Ok(())
                })?;
            }
            self.quota_check = Some(QuotaCheck { job, agent, result });
        }
        let check = self.quota_check.as_ref().expect("quota check started");
        let quota = match check.result.try_recv() {
            Ok(quota) => quota,
            Err(TryRecvError::Disconnected) => LiveQuota::default(),
            Err(TryRecvError::Empty) => return Ok((true, false)),
        };
        self.quota_check = None;
        let mut choice = JobQuota::default();
        if let Some(window) = quota.near_limit((self.clock)()) {
            let enabled = Config::load(&self.paths).map(|cfg| cfg.enabled_agents()).unwrap_or_default();
            let alternative = self.def.roles.values().map(|def| def.agent).chain(AgentKind::ALL)
                .find(|other| *other != agent && enabled.contains(other) && (*other != AgentKind::Agy || self.def.roles[role].subagents));
            let choices = match (alternative, window.resets_at_ms) {
                (Some(other), Some(_)) => format!("Use {} once, go on, or wait.", other.name()),
                (Some(other), None) => format!("Use {} once, or go on.", other.name()),
                (None, Some(_)) => "Go on, or wait.".into(),
                (None, None) => "Go on?".into(),
            };
            let text = format!("{} · {choices}", warning_text(agent, window));
            choice.card = Some(self.show(role, 0, &text, &Card::QuotaWarning {
                job, agent, alternative, label: window.label.clone(), percent: window.percent,
                reset: window.resets_at_ms,
            })?);
            db::set_job(&self.store.conn, &self.session, job, JobState::Waits)?;
        }
        let gated = choice.card.is_some();
        self.runtime.job_quota.insert(job, choice);
        Ok((gated, gated))
    }

    pub(super) fn quota_answer(&mut self, id: i64, card: &Card, decision: &Decision) -> Result<()> {
        let Card::QuotaWarning { job, alternative, reset, .. } = card else { unreachable!() };
        let choice = self.runtime.job_quota.get_mut(job).filter(|choice| choice.card == Some(id)).context("this job no longer waits for quota")?;
        let text = match decision {
            Decision::UseAlternative => {
                choice.alternate = Some(alternative.context("no other agent is turned on for this job")?);
                "use another agent for this job"
            }
            Decision::Allow => "go on",
            Decision::WaitForQuota => {
                choice.until = Some(reset.context("frag does not know when the quota resets, so it cannot wait for it")?);
                "wait for the quota reset"
            }
            Decision::Deny { .. } => bail!("choose use-alternative, once (go on), or wait"),
        };
        choice.card = None;
        self.settle(id, Some(decision), text)
    }

    pub(super) fn alternate(&self, job: Option<JobId>) -> Option<AgentKind> {
        self.runtime.job_quota.get(&job?).and_then(|choice| choice.alternate)
    }

    /// Whether the user has not chosen yet. A choice stays with its job, a question does not.
    pub(super) fn has_no_choice(&self, job: JobId) -> bool { self.runtime.job_quota.get(&job).is_none_or(|choice| choice.card.is_some()) }

    /// Ends all that hangs on a job's quota choice: the check, the question, the agent for this job with its session and
    /// its used up quota, and the wait.
    pub(super) fn end_choice(&mut self, job: JobId) -> Result<()> {
        self.quota_check.take_if(|check| check.job == job);
        let Some(choice) = self.runtime.job_quota.remove(&job) else { return Ok(()) };
        if let Some(card) = choice.card { self.settle(card, None, "withdrawn")?; }
        let Some(agent) = choice.alternate else { return Ok(()) };
        let Some(role) = db::find_job(&self.store.conn, &self.session, job)?.map(|job| job.role) else { return Ok(()) };
        let others = self.flow.open().any(|(id, job)| job.role == role && self.alternate(Some(id)) == Some(agent));
        if others || self.def.roles.get(&role).is_some_and(|def| def.agent == agent) { return Ok(()); }
        // A job that goes on with another agent waits no longer.
        if self.flow.job(job).is_some() { self.lift(&role, agent, None) } else { self.withdraw_limit(&role, agent) }
    }
}

fn warning_text(agent: AgentKind, window: &QuotaWindow) -> String {
    let when = window.resets_at_ms.map_or_else(|| "Reset time unknown.".into(),
        |reset| format!("Resets at {}.", crate::model::local_time(reset)));
    format!("{} · {} is {:.1}% used. {when}", agent.name(), window.label, window.percent * 100.0)
}
