//! What the agents may do: the policy first, then the user, and the recorder before anything runs.

use super::turns::Item;
use super::*;
use crate::crew::db::{Card, Decision, Scope};
use crate::crew::def::Access;
use crate::crew::driver::{self as agents, Decided};
use crate::crew::flow::Input;
use crate::crew::policy::{self, OwnedKind, OwnedRequest, Verdict};
use crate::crew::record::paths::{paths_in_command, resolved};
use crate::crew::report::RefusedBy;
use anyhow::Context;
use serde_json::json;

/// What the user allowed a role until the crew ends. It is never written down.
#[derive(PartialEq)]
pub(super) enum Grant {
    Command { line: String, cwd: PathBuf },
    /// Edits of files that lie in this folder itself.
    Folder(PathBuf),
}

impl Grant {
    /// What an answer for the whole crew allows. Nothing where frag cannot say what the same request would be.
    fn of(request: &OwnedRequest) -> Vec<Self> {
        match &request.kind {
            OwnedKind::Command(line) => vec![Self::Command { line: line.clone(), cwd: request.cwd.clone() }],
            OwnedKind::Edit(paths) => {
                let folder = |path: &PathBuf| resolved(&request.cwd.join(path)).last().and_then(|real| real.parent()).map(Path::to_path_buf);
                paths.iter().map(folder).collect::<Option<Vec<_>>>().unwrap_or_default().into_iter().map(Self::Folder).collect()
            }
            _ => Vec::new(),
        }
    }
}

/// A request without an answer, and its card if the user has to give it.
pub(super) struct Open {
    request: OwnedRequest,
    escalated: bool,
    card: Option<i64>,
}

/// An action as the card shows it.
fn describe(request: &OwnedRequest) -> String {
    match &request.kind {
        OwnedKind::Command(line) => line.clone(),
        OwnedKind::Read(path) => format!("read {}", path.display()),
        OwnedKind::Edit(paths) => format!("change {}", paths.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join(", ")),
        OwnedKind::Tool { server, name } => format!("use the tool {name} of {server}"),
        OwnedKind::Network(target) => format!("connect to {target}"),
        OwnedKind::Delegate => "start a subagent".into(),
        OwnedKind::Unknown => "do something frag does not know".into(),
    }
}

impl Runner {
    /// `escalated`: it would run outside the agent's sandbox. That its text is harmless is then not enough.
    pub(super) fn request(&mut self, role: &str, id: String, request: OwnedRequest, escalated: bool) -> Result<()> {
        let own = self.live(role).turn.as_ref().is_none_or(|turn| turn.item == Some(Item::Own));
        if !own && self.flow.stopped() {
            return self.refuse(role, &id, &request, "the user stopped the crew", RefusedBy::User("stopped".into()));
        }
        let verdict = self.permission(role, &request, escalated);
        if let Verdict::Refuse(reason) = verdict {
            return self.refuse(role, &id, &request, reason, policy_refusal(reason));
        }
        let grants = if escalated { Vec::new() } else { Grant::of(&request) };
        let granted = !grants.is_empty() && grants.iter().all(|grant| self.live(role).grants.contains(grant));
        match verdict {
            // Nothing stands behind Antigravity, so there the user decides.
            Verdict::Agent if !granted && self.agent(role) != AgentKind::Agy => self.release(role, id, request, agents::Decision::Agent),
            Verdict::Card | Verdict::Agent if !granted => {
                self.ask(role, &id, request, escalated)?;
                self.answer_agent(role, id, agents::Decision::Ask)
            }
            _ => self.release(role, id, request, agents::Decision::Allow),
        }
    }

    /// What the present mode says. No mode lets through by itself what frag does not know.
    fn permission(&self, role: &str, request: &OwnedRequest, escalated: bool) -> Verdict {
        let def = &self.def.roles[role];
        if request.kind == OwnedKind::Unknown && def.access != Access::Read { return Verdict::Card; }
        let judge = |request| policy::decide_request(self.def.mode, def.access, def.subagents, &request);
        let known = request.as_request(self.recorder.project());
        match judge(known) {
            Verdict::Allow | Verdict::Agent if escalated => judge(policy::Request { kind: policy::Kind::Unknown, ..known }),
            verdict => verdict,
        }
    }

    fn turn_id(&self, role: &str) -> i64 { self.roles.get(role).and_then(|live| live.turn.as_ref()).map_or(0, |turn| turn.id) }

    /// Shows a request to the user.
    fn ask(&mut self, role: &str, id: &str, request: OwnedRequest, escalated: bool) -> Result<()> {
        let (turn, what) = (self.turn_id(role), describe(&request));
        let lasting = !escalated && !Grant::of(&request).is_empty();
        let card = self.show(role, turn, &what, &Card::Permission { what: what.clone(), request: request.clone(), lasting })?;
        if let Some(turn) = &mut self.live(role).turn { turn.requests.insert(id.into(), Open { request, escalated, card: Some(card) }); }
        Ok(())
    }

    /// Lets an action run, once what it may change is kept. Without that it does not run.
    fn release(&mut self, role: &str, id: String, request: OwnedRequest, decision: agents::Decision) -> Result<()> {
        let paths: Vec<PathBuf> = match &request.kind {
            OwnedKind::Edit(paths) => paths.iter().map(|path| request.cwd.join(path)).collect(),
            OwnedKind::Command(line) => paths_in_command(line, &request.cwd, &self.paths.home),
            _ => Vec::new(),
        };
        let (role, turn, named) = (role.to_owned(), self.turn_id(role), paths.clone());
        self.with_record(move |recorder| if paths.is_empty() { Ok(()) } else { recorder.before(turn, &paths) }, move |this, kept| {
            if let Err(error) = kept {
                let reason = format!("frag could not record the files before the change: {error:#}");
                this.event(Entry::new(Kind::Error, &reason).role(&role).parent(turn))?;
                return this.refuse(&role, &id, &request, &reason, RefusedBy::Frag(format!("{error:#}")));
            }
            this.command_allowed(&role, &request, &named);
            if let Some(turn) = &mut this.live(&role).turn { turn.named.extend(named); }
            if decision == agents::Decision::Agent { return this.leave_to_agent(&role, id, request); }
            this.allowed(&role, &describe(&request))?;
            this.answer_agent(&role, id, decision)
        })
    }

    /// Gives the agent its answer once everything about it is written down.
    fn answer_agent(&mut self, role: &str, id: String, decision: agents::Decision) -> Result<()> {
        let role = role.to_owned();
        self.after_commit(move |this| this.decide(&role, &id, decision).map(drop))
    }

    /// The agent's own sandbox or check decides. Where there is none it asks the user after all.
    fn leave_to_agent(&mut self, role: &str, id: String, request: OwnedRequest) -> Result<()> {
        let role = role.to_owned();
        self.after_commit(move |this| match this.decide(&role, &id, agents::Decision::Agent)? {
            Some(Decided::Card) => this.atomic(|this| this.ask(&role, &id, request, false)),
            Some(Decided::Answered) => this.atomic(|this| this.allowed(&role, &describe(&request))),
            None => Ok(()),
        })
    }

    /// None when the agent does not wait for the answer any more.
    fn decide(&mut self, role: &str, id: &str, decision: agents::Decision) -> Result<Option<Decided>> {
        let process = self.live(role).process.as_mut().context("the agent does not run");
        match process.and_then(|process| process.driver.decide(&id.to_owned(), decision)) {
            Ok(decided) => Ok(Some(decided)),
            Err(error) => self.atomic(|this| {
                this.event(Entry::new(Kind::Error, &format!("no answer was possible: {error:#}")).role(role))?;
                if let Some(open) = this.take_request(role, id) { this.withdraw(&open)?; }
                Ok(None)
            }),
        }
    }

    fn refuse(&mut self, role: &str, id: &str, request: &OwnedRequest, reason: &str, by: RefusedBy) -> Result<()> {
        if let Some(turn) = &mut self.live(role).turn { turn.told.push(reason.into()); }
        self.refused_request(role, &describe(request), by, request)?;
        self.answer_agent(role, id.to_owned(), agents::Decision::Deny { reason: reason.into() })
    }

    fn allowed(&mut self, role: &str, what: &str) -> Result<()> {
        if let Some(turn) = &mut self.live(role).turn { turn.seen.facts.allowed(what); }
        self.keep_facts(role)
    }

    fn take_request(&mut self, role: &str, id: &str) -> Option<Open> {
        self.live(role).turn.as_mut()?.requests.remove(id)
    }

    /// Settles every open permission that the new mode forbids.
    pub(super) fn withdraw_forbidden_permissions(&mut self) -> Result<()> {
        let mut forbidden = Vec::new();
        for (role, live) in &self.roles {
            let Some(turn) = &live.turn else { continue };
            for (id, open) in &turn.requests {
                if let Verdict::Refuse(reason) = self.permission(role, &open.request, open.escalated) {
                    forbidden.push((role.clone(), id.clone(), reason));
                }
            }
        }
        for (role, id, reason) in forbidden {
            if let Some(open) = self.take_request(&role, &id) {
                self.withdraw_permission(&role, &id, &open, reason)?;
            }
        }
        Ok(())
    }

    fn withdraw_permission(&mut self, role: &str, id: &str, open: &Open, reason: &str) -> Result<()> {
        self.refuse(role, id, &open.request, reason, policy_refusal(reason))?;
        if let Some(card) = open.card {
            self.settle(card, None, &format!("withdrawn: {reason}"))?;
        }
        Ok(())
    }

    /// Asks the user.
    pub(super) fn show(&mut self, role: &str, turn: i64, text: &str, card: &Card) -> Result<i64> {
        let id = db::add_card(&self.store.conn, &self.session, role, turn, card)?;
        self.event(Entry::new(Kind::Card, text).role(role).with(json!({"card": id})))?;
        Ok(id)
    }

    pub(super) fn settle(&self, card: i64, answer: Option<&Decision>, text: &str) -> Result<()> {
        db::settle(&self.store.conn, card, answer)?;
        self.event(Entry::new(Kind::Settled, text).with(json!({"card": card})))?;
        Ok(())
    }

    /// Nobody waits for this answer any more.
    pub(super) fn withdraw(&self, open: &Open) -> Result<()> { open.card.map_or(Ok(()), |card| self.settle(card, None, "withdrawn")) }

    /// The user's answer to a card.
    pub(super) fn answer(&mut self, card: i64, decision: Decision, scope: Scope) -> Result<()> {
        let cards = db::cards(&self.store.conn, &self.session)?;
        let (_, role, found) = cards.into_iter().find(|(id, ..)| *id == card).with_context(|| format!("no open question {card}"))?;
        let yes = decision == Decision::Allow;
        match found {
            Card::Rounds => {
                let open: Vec<JobId> = self.flow.open().map(|(id, _)| id).collect();
                self.flow.apply(Input::MoreRounds(yes))?;
                for id in open {
                    if self.flow.job(id).is_none() { self.drop_job(id)?; }
                }
                self.settle(card, Some(&decision), if yes { "go on" } else { "stop" })?;
                if !yes { self.notice("The crew stopped after three rounds of jobs. The jobs that waited will not run.")?; }
                Ok(())
            }
            Card::Quota { .. } => self.lift(&role, Some(&decision)),
            Card::Permission { lasting, .. } => {
                ensure!(!yes || scope == Scope::Once || lasting, "this can only be allowed once");
                self.permit(&role, card, decision, scope)
            }
        }
    }

    fn permit(&mut self, role: &str, card: i64, decision: Decision, scope: Scope) -> Result<()> {
        let turn = self.live(role).turn.as_mut().with_context(|| format!("no open question {card}"))?;
        let id = turn.requests.iter().find(|(_, open)| open.card == Some(card)).map(|(id, _)| id.clone());
        let id = id.with_context(|| format!("no open question {card}"))?;
        let Some(open) = turn.requests.remove(&id) else { return Ok(()) };
        // The mode or the role may have changed since.
        if let Verdict::Refuse(reason) = self.permission(role, &open.request, open.escalated) {
            return self.withdraw_permission(role, &id, &open, reason);
        }
        match &decision {
            Decision::Allow => {
                if scope == Scope::Crew { self.live(role).grants.extend(Grant::of(&open.request)); }
                self.settle(card, Some(&decision), if scope == Scope::Crew { "allowed until the crew ends" } else { "allowed once" })?;
                self.release(role, id, open.request, agents::Decision::Allow)
            }
            Decision::Deny { reason } => {
                self.refuse(role, &id, &open.request, reason, RefusedBy::User(reason.clone()))?;
                self.settle(card, Some(&decision), &format!("refused: {reason}"))
            }
        }
    }

    /// Whether a role has a turn of the flow, so that it cannot change now.
    pub(super) fn works(&self, role: &str) -> bool {
        self.roles.get(role).and_then(|live| live.turn.as_ref()).is_some_and(|turn| turn.item != Some(Item::Own))
    }
}

fn policy_refusal(reason: &str) -> RefusedBy {
    if reason.contains("plan mode") { RefusedBy::Mode } else { RefusedBy::Access }
}
