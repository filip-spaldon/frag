//! What the agents may do: the policy first, then the user, and the recorder before anything runs.

use super::turns::Item;
use super::*;
use crate::crew::db::{Card, Decision, Scope};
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
            return self.refuse(role, &id, &describe(&request), "the user stopped the crew", RefusedBy::User("stopped".into()));
        }
        let def = &self.def.roles[role];
        let judge = |request| policy::decide_request(self.def.mode, def.access, def.subagents, &request);
        let known = request.as_request(self.recorder.project());
        let verdict = match judge(known) {
            Verdict::Allow | Verdict::Agent if escalated => judge(policy::Request { kind: policy::Kind::Unknown, ..known }),
            verdict => verdict,
        };
        let grants = if escalated { Vec::new() } else { Grant::of(&request) };
        let granted = !grants.is_empty() && grants.iter().all(|grant| self.live(role).grants.contains(grant));
        let verdict = match verdict { Verdict::Card | Verdict::Agent if granted => Verdict::Allow, verdict => verdict };
        if let Verdict::Refuse(reason) = verdict {
            let by = if reason.contains("plan mode") { RefusedBy::Mode } else { RefusedBy::Access };
            return self.refuse(role, &id, &describe(&request), reason, by);
        }
        // The agent's own check may let it run at once.
        if verdict != Verdict::Card && !self.prepare(role, &id, &request)? { return Ok(()); }
        let what = describe(&request);
        match self.decide(role, &id, verdict.into())? {
            Some(Decided::Card) => {
                let lasting = !grants.is_empty();
                let turn = self.turn_id(role);
                let card = self.show(role, turn, &what, &Card::Permission { what: what.clone(), request: request.clone(), lasting })?;
                if let Some(turn) = &mut self.live(role).turn { turn.requests.insert(id, Open { request, card: Some(card) }); }
            }
            Some(Decided::Answered) => self.allowed(role, &what)?,
            None => {}
        }
        Ok(())
    }

    fn turn_id(&self, role: &str) -> i64 { self.roles.get(role).and_then(|live| live.turn.as_ref()).map_or(0, |turn| turn.id) }

    /// Keeps what the action may change. Without that it does not run.
    fn prepare(&mut self, role: &str, id: &str, request: &OwnedRequest) -> Result<bool> {
        let paths = match &request.kind {
            OwnedKind::Edit(paths) => paths.iter().map(|path| request.cwd.join(path)).collect(),
            OwnedKind::Command(line) => paths_in_command(line, &request.cwd, &self.paths.home),
            _ => return Ok(true),
        };
        let turn = self.turn_id(role);
        let Err(error) = self.record(|recorder| recorder.before(turn, &paths)) else { return Ok(true) };
        let reason = format!("frag could not record the files before the change: {error:#}");
        self.event(Entry::new(Kind::Error, &reason).role(role).parent(turn))?;
        self.refuse(role, id, &describe(request), &reason, RefusedBy::Frag(format!("{error:#}")))?;
        Ok(false)
    }

    /// Answers the agent. None when it does not wait for the answer any more.
    fn decide(&mut self, role: &str, id: &str, decision: agents::Decision) -> Result<Option<Decided>> {
        let process = self.live(role).process.as_mut().context("the agent does not run")?;
        match process.driver.decide(&id.to_owned(), decision) {
            Ok(decided) => Ok(Some(decided)),
            Err(error) => {
                self.event(Entry::new(Kind::Error, &format!("no answer was possible: {error:#}")).role(role))?;
                Ok(None)
            }
        }
    }

    fn refuse(&mut self, role: &str, id: &str, what: &str, reason: &str, by: RefusedBy) -> Result<()> {
        if let Some(turn) = &mut self.live(role).turn { turn.told.push(reason.into()); }
        self.decide(role, id, agents::Decision::Deny { reason: reason.into() })?;
        self.refused(role, what, by)
    }

    fn allowed(&mut self, role: &str, what: &str) -> Result<()> {
        if let Some(turn) = &mut self.live(role).turn { turn.seen.facts.allowed(what); }
        self.keep_facts(role)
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
                self.save_flow()
            }
            Card::Quota { .. } => self.lift(&role, Some(&decision)),
            Card::Permission { what, lasting, .. } => {
                ensure!(!yes || scope == Scope::Once || lasting, "this can only be allowed once");
                self.permit(&role, card, &what, decision, scope)
            }
        }
    }

    fn permit(&mut self, role: &str, card: i64, what: &str, decision: Decision, scope: Scope) -> Result<()> {
        let turn = self.live(role).turn.as_mut().with_context(|| format!("no open question {card}"))?;
        let id = turn.requests.iter().find(|(_, open)| open.card == Some(card)).map(|(id, _)| id.clone());
        let id = id.with_context(|| format!("no open question {card}"))?;
        let Some(open) = turn.requests.remove(&id) else { return Ok(()) };
        match &decision {
            Decision::Allow => {
                if !self.prepare(role, &id, &open.request)? { return self.settle(card, None, "not possible"); }
                if self.decide(role, &id, agents::Decision::Allow)?.is_none() { return self.withdraw(&open); }
                self.allowed(role, what)?;
                if scope == Scope::Crew { self.live(role).grants.extend(Grant::of(&open.request)); }
                self.settle(card, Some(&decision), if scope == Scope::Crew { "allowed until the crew ends" } else { "allowed once" })
            }
            Decision::Deny { reason } => {
                self.refuse(role, &id, what, reason, RefusedBy::User(reason.clone()))?;
                self.settle(card, Some(&decision), &format!("refused: {reason}"))
            }
        }
    }

    /// Whether a role has a turn of the flow, so that it cannot change now.
    pub(super) fn works(&self, role: &str) -> bool {
        self.roles.get(role).and_then(|live| live.turn.as_ref()).is_some_and(|turn| turn.item != Some(Item::Own))
    }
}
