//! Live quota checks gate a job before its first turn.

use super::*;
use crate::crew::db::{Card, Decision, JobState};
use crate::usage::{LiveQuota, QuotaWindow};
use std::sync::mpsc::{self, Receiver, TryRecvError};

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct JobQuota {
    pub alternate: Option<AgentKind>,
    pub native: Option<String>,
    card: Option<i64>,
    pub until: Option<i64>,
}

pub(super) struct QuotaCheck {
    job: JobId,
    agent: AgentKind,
    result: Receiver<LiveQuota>,
}

impl Runner {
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
            let alternative = self.def.roles.values().map(|def| def.agent).chain(AgentKind::ALL)
                .find(|other| *other != agent && (*other != AgentKind::Agy || self.def.roles[role].subagents))
                .expect("Claude or Codex can be offered");
            let text = format!("{} · Use {} once, go on, or wait.", warning_text(agent, window), alternative.name());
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
                choice.alternate = Some(*alternative);
                "use another agent for this job"
            }
            Decision::Allow => "go on",
            Decision::WaitForQuota => {
                // With no advertised reset, keep the card available for the user to start the job.
                let Some(reset) = reset else { return Ok(()) };
                choice.until = Some(*reset);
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

    /// Withdraw a preflight card when its job is put back in the queue.
    pub(super) fn cancel_preflight(&mut self, job: JobId) -> Result<()> {
        self.quota_check = None;
        if let Some(card) = self.runtime.job_quota.get(&job).and_then(|choice| choice.card) {
            self.settle(card, None, "withdrawn")?;
            self.runtime.job_quota.remove(&job);
        }
        Ok(())
    }
}

fn warning_text(agent: AgentKind, window: &QuotaWindow) -> String {
    let when = window.resets_at_ms.map_or_else(|| "Reset time unknown.".into(),
        |reset| format!("Resets at {}.", crate::model::local_time(reset)));
    format!("{} · {} is {:.1}% used. {when}", agent.name(), window.label, window.percent * 100.0)
}
