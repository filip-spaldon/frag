//! What the subagents of an agent do and did, from the events frag has anyway.

use super::Tokens;
use super::db::{Event, JobState, Kind};
use super::doing::{Doing, doing};
use super::view::View;
use std::collections::HashSet;

/// An agent that one of the agents started for a part of its work.
pub struct Subagent {
    /// The event it began with.
    pub event: i64,
    /// What its agent calls it. Empty if it has no name.
    pub name: String,
    pub began: i64,
    /// None while it works.
    pub ended: Option<i64>,
    /// None if its agent did not say how it went.
    pub ok: Option<bool>,
    /// What it used in all, once its agent has said so.
    pub tokens: Tokens,
    pub doing: Doing,
}

impl View {
    /// The subagents that began in these events, all of one role, oldest first.
    pub fn subagents<'a>(&self, events: impl Iterator<Item = &'a Event> + Clone, now: i64) -> Vec<Subagent> {
        let begun = events.clone().filter(|event| event.kind == Kind::Subagent && event.payload["ended"].is_null());
        begun.filter_map(|start| {
            let id = start.payload["native_id"].as_str()?;
            // One that goes on after a restart of its agent can begin twice.
            if events.clone().any(|event| event.kind == Kind::Subagent && event.payload["ended"].is_null() && event.payload["native_id"] == id && event.id < start.id) { return None; }
            let end = events.clone().filter(|event| event.kind == Kind::Subagent && event.payload["ended"] == true && event.payload["native_id"] == id).last();
            let mut tools: HashSet<&str> = HashSet::new();
            let steps: Vec<&Event> = events.clone().filter(|event| match (event.kind, event.payload["id"].as_str()) {
                (Kind::Tool, Some(tool)) if event.payload["agent"] == id => { tools.insert(tool); true }
                (Kind::ToolEnd, Some(tool)) => tools.contains(tool),
                _ => false,
            }).collect();
            let goes_on = end.is_some_and(|end| steps.iter().any(|step| step.kind == Kind::Tool && step.id > end.id));
            let last = steps.last().map_or(start.at, |event| event.at);
            let ended = match end {
                Some(end) if !goes_on => Some(end.at),
                // Its agent has said nothing, but is done itself.
                _ => self.is_done(start).then_some(last),
            };
            let name = if start.text == id { String::new() } else { start.text.clone() };
            Some(Subagent { event: start.id, name, began: start.at, ended, ok: end.filter(|_| !goes_on).and_then(|end| end.payload["ok"].as_bool()),
                tokens: end.and_then(|end| serde_json::from_value(end.payload["tokens"].clone()).ok()).unwrap_or_default(), doing: doing(steps.iter().copied(), &self.cwd, now) })
        }).collect()
    }

    /// Whether the job of an event is over, or the turn of the conversation it belongs to.
    fn is_done(&self, event: &Event) -> bool {
        match event.job {
            Some(job) => self.jobs.get(&job).is_none_or(|job| !matches!(job.job.state, JobState::Runs | JobState::Waits)),
            None => self.turns.iter().enumerate().find(|(_, turn)| turn.events.iter().any(|one| one.id == event.id)).is_none_or(|(at, turn)| self.is_over(at, turn)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn events(all: &[(i64, Kind, &str, Value)]) -> Vec<Event> {
        all.iter().map(|(id, kind, text, payload)| Event { id: *id, at: id * 1000, kind: *kind, role: Some("executor".into()), job: Some(1), parent: None, text: (*text).into(), payload: payload.clone() }).collect()
    }

    #[test]
    fn a_subagent_works_until_its_agent_says_so_or_is_done() {
        let view = crate::crew::view::tests::view(&[]);
        let start = (1, Kind::Subagent, "Find it", json!({"native_id": "a"}));
        let tool = |id: i64| (id, Kind::Tool, "cargo test", json!({"id": id.to_string(), "name": "Bash", "agent": "a"}));
        let end = |id: i64| (id, Kind::Subagent, "", json!({"native_id": "a", "ended": true, "ok": true, "tokens": {"new": 5, "cached": 0, "out": 2}}));
        let of = |all: &[(i64, Kind, &str, Value)]| view.subagents(events(all).iter(), 60_000).into_iter().map(|one| (one.name, one.ended, one.ok, one.tokens.out, one.doing.words)).collect::<Vec<_>>();
        // The view knows no such job, so its agent is done: the last step was its end, as far as frag knows.
        assert_eq!(of(&[start.clone(), tool(3)]), [("Find it".into(), Some(3000), None, 0, "runs cargo test".into())]);
        assert_eq!(of(&[start.clone(), tool(3), end(4)]), [("Find it".into(), Some(4000), Some(true), 2, "runs cargo test".into())]);
        // It was told to go on. A second start is the same one, and one without a name has none.
        assert_eq!(of(&[start.clone(), end(4), (5, Kind::Subagent, "again", start.3.clone()), tool(6)]), [("Find it".into(), Some(6000), None, 2, "runs cargo test".into())]);
        assert_eq!(of(&[(1, Kind::Subagent, "a", json!({"native_id": "a"}))])[0].0, "");
    }
}
