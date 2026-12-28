//! What the subagents of an agent do and did, from the events frag has anyway.

use super::Tokens;
use super::db::{Event, JobState, Kind};
use super::doing::{Doing, doing};
use super::view::View;
use std::cell::OnceCell;
use std::collections::HashMap;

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
    /// The subagents that began in these events, all of one role, oldest first. The events belong to one turn of the conversation.
    pub fn subagents<'a>(&self, events: impl Iterator<Item = &'a Event>, now: i64) -> Vec<Subagent> {
        struct Known<'a> { start: &'a Event, steps: Vec<&'a Event>, end: Option<&'a Event>, tokens: Tokens }
        let mut all: Vec<Known> = Vec::new();
        let (mut by_id, mut by_tool): (HashMap<&str, usize>, HashMap<&str, usize>) = Default::default();
        for event in events {
            let of = |field: &str| event.payload[field].as_str();
            match event.kind {
                Kind::Subagent => {
                    let Some(id) = of("native_id") else { continue };
                    match by_id.get(id).map(|at| &mut all[*at]) {
                        Some(one) if event.payload["ended"] == true => {
                            one.end = Some(event);
                            one.tokens += serde_json::from_value(event.payload["tokens"].clone()).unwrap_or_default();
                        }
                        // It was told to go on, or its agent has started again.
                        Some(one) => one.end = None,
                        None if event.payload["ended"].is_null() => {
                            by_id.insert(id, all.len());
                            all.push(Known { start: event, steps: Vec::new(), end: None, tokens: Tokens::default() });
                        }
                        None => {}
                    }
                }
                Kind::Tool => if let Some(at) = of("agent").and_then(|id| by_id.get(id)).copied() {
                    if let Some(tool) = of("id") { by_tool.insert(tool, at); }
                    all[at].end = None;
                    all[at].steps.push(event);
                },
                Kind::ToolEnd => if let Some(at) = of("id").and_then(|tool| by_tool.get(tool)) { all[*at].steps.push(event); },
                _ => {}
            }
        }
        let turn = OnceCell::new();
        all.into_iter().map(|Known { start, steps, end, tokens }| {
            let last = steps.last().map_or(start.at, |event| event.at);
            let ended = match end {
                Some(end) if end.payload["before"] == true => Some(last),
                Some(end) => Some(end.at),
                // Its agent has said nothing, but is done itself.
                None => match start.job {
                    Some(job) => self.jobs.get(&job).is_none_or(|job| !matches!(job.job.state, JobState::Runs | JobState::Waits)),
                    None => *turn.get_or_init(|| self.is_done(start)),
                }.then_some(last),
            };
            let name = if start.payload["native_id"] == start.text.as_str() { String::new() } else { start.text.clone() };
            Subagent { event: start.id, name, began: start.at, ended, ok: end.and_then(|end| end.payload["ok"].as_bool()), tokens,
                doing: doing(steps.iter().copied(), &self.cwd, now) }
        }).collect()
    }

    /// Whether the turn of the conversation that an event belongs to is over.
    fn is_done(&self, event: &Event) -> bool {
        self.turns.iter().enumerate().find(|(_, turn)| turn.events.iter().any(|one| one.id == event.id)).is_none_or(|(at, turn)| self.is_over(at, turn))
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
        // Both times count. One that was told to go on works, also before it does something.
        assert_eq!(of(&[start.clone(), end(4), (5, Kind::Subagent, "again", start.3.clone()), end(6)]), [("Find it".into(), Some(6000), Some(true), 4, "thinks".into())]);
        assert_eq!(of(&[start.clone(), end(4), (5, Kind::Subagent, "again", start.3.clone())])[0].2, None);
        // Nobody knows when one ended that frag did not see.
        assert_eq!(of(&[start.clone(), tool(3), (9, Kind::Subagent, "", json!({"native_id": "a", "ended": true, "before": true}))])[0].1, Some(3000));
        assert_eq!(of(&[(1, Kind::Subagent, "a", json!({"native_id": "a"}))])[0].0, "");
    }
}
