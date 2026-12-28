//! What a window shows of a crew: its conversation as turns, the jobs with their times, what asks and what is open.

use super::JobId;
use super::db::{self, Card, Event, JobState, Kind, State};
use super::def::{COORDINATOR, CrewDef, RoleDef};
use crate::store::Store;
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

pub struct Message {
    pub id: i64,
    pub at: i64,
    pub text: String,
    /// With the numbers its text gives them.
    pub images: Vec<(usize, std::path::PathBuf)>,
    /// Stop dropped it before anybody read it.
    pub dropped: bool,
    /// It came at its time: how often.
    pub comes: Option<String>,
    /// It came in the middle of the work, and this role got it.
    pub added: Option<String>,
    /// When it was written, if it waited in the queue.
    pub written: Option<i64>,
    /// The Coordinator took it out of an earlier message.
    pub split: bool,
}

/// How frag tells a session, and the agents, that it is Solo from now on, or a crew.
pub(super) const TURNED: &str = "From here on";

/// Where a session changed from a crew into Solo or back.
pub struct Turned<'a> {
    pub solo: bool,
    /// The crew it is now; empty in Solo.
    pub name: &'a str,
    /// Who does what since.
    pub text: &'a str,
}

impl<'a> Turned<'a> {
    pub fn of(event: &'a Event) -> Option<Self> {
        if event.kind != Kind::Notice || event.role.is_some() { return None; }
        let rest = event.text.strip_prefix(TURNED)?;
        if let Some(text) = rest.strip_prefix(" this is Solo: ") { return Some(Self { solo: true, name: "", text }); }
        let (name, text) = rest.strip_prefix(" the crew ")?.split_once(" works in this session: ")?;
        Some(Self { solo: false, name, text })
    }
}

/// What the crew did for one or more messages of the user, or by itself.
#[derive(Default)]
pub struct Turn {
    pub messages: Vec<Message>,
    /// The Coordinator has got the messages.
    pub taken: bool,
    pub events: Vec<Event>,
    pub jobs: Vec<JobId>,
}

impl Turn {
    /// What it is known by: its place can change while messages wait.
    pub fn id(&self) -> Option<i64> { self.events.first().map(|event| event.id) }

    /// Whether the turn of an agent that began with `start` is over.
    fn ended(&self, start: &Event) -> bool { self.events.iter().any(|event| event.kind == Kind::TurnEnd && event.parent == Some(start.id)) }

    /// The user stopped the crew in it.
    pub fn stopped(&self) -> bool { self.events.iter().any(|event| event.kind == Kind::TurnEnd && event.payload["stopped"] == true) }

    /// The one message of the crew that the conversation shows: its answer, or what it asks the user.
    pub fn answer(&self) -> Option<&Event> {
        self.events.iter().rev().find(|event| matches!(event.kind, Kind::Answer | Kind::Question))
    }

    /// The skills its agents have loaded, each once, with the role that did.
    pub fn skills(&self) -> Vec<(&str, &str)> {
        let mut found: Vec<(&str, &str)> = Vec::new();
        for event in &self.events {
            let Some(name) = skill(event) else { continue };
            if !found.iter().any(|(known, _)| *known == name) { found.push((name, event.role.as_deref().unwrap_or(COORDINATOR))); }
        }
        found
    }
}

impl View {
    /// The agent a role had in a turn: it can have another one by now.
    pub fn agent_in(&self, turn: Option<&Turn>, role: &str) -> Option<crate::model::AgentKind> {
        let ran = turn.and_then(|turn| turn.events.iter().rev().find(|event| event.kind == Kind::Turn && event.role.as_deref() == Some(role) && event.payload["agent"].is_string()));
        ran.and_then(|event| event.payload["agent"].as_str().and_then(crate::model::AgentKind::parse)).or_else(|| self.def.roles.get(role).map(|role| role.agent))
    }

    /// The agent that did what an event tells. A role can get another one within a turn of the conversation.
    pub fn agent_at(&self, turn: Option<&Turn>, event: &Event) -> Option<crate::model::AgentKind> {
        let start = || turn.zip(event.parent).and_then(|(turn, start)| turn.events.iter().find(|event| event.id == start && event.kind == Kind::Turn));
        Some(event).filter(|event| event.kind == Kind::Turn).or_else(start).and_then(|start| start.payload["agent"].as_str()).and_then(crate::model::AgentKind::parse)
            .or_else(|| self.agent_in(turn, event.role.as_deref().unwrap_or(COORDINATOR)))
    }

    /// Whether the session was Solo in a turn: it can be a crew by now, or the other way round.
    pub fn solo_in(&self, turn: Option<&Turn>) -> bool {
        let next = turn.and_then(Turn::id).and_then(|id| self.turned.iter().find(|(at, _)| *at > id));
        next.map_or(self.def.solo, |(_, solo)| !solo)
    }

    /// Whether it has been a crew and Solo.
    pub fn has_turned(&self) -> bool { !self.turned.is_empty() }

    fn called(&self, turn: Option<&Turn>, agent: Option<crate::model::AgentKind>, role: &str) -> String {
        match agent {
            Some(agent) if role == COORDINATOR && self.solo_in(turn) => agent.name().into(),
            _ if self.solo_in(turn) == self.def.solo => self.def.title(role),
            _ => super::def::role_name(role),
        }
    }

    /// The name that belongs to it.
    pub fn title_at(&self, turn: Option<&Turn>, event: &Event) -> String {
        self.called(turn, self.agent_at(turn, event), event.role.as_deref().unwrap_or(COORDINATOR))
    }

    /// A role as the user reads it beside what it did in a turn. In Solo the agent stands for itself.
    pub fn title_in(&self, turn: Option<&Turn>, role: &str) -> String {
        self.called(turn, self.agent_in(turn, role), role)
    }
}

/// Claude Code has a tool for skills; the other agents read the file.
fn skill(event: &Event) -> Option<&str> {
    if event.kind != Kind::Tool { return None; }
    let name = if event.payload["name"] == "Skill" {
        event.text.split_whitespace().next().filter(|name| *name != "Skill")?
    } else {
        let mut words = event.text.split_whitespace();
        let reads = ["read", "view", "open", "cat", "bat", "head", "sed", "less"];
        // A path alone is a file that was read.
        if !reads.contains(&words.next()?.to_lowercase().as_str()) && words.next().is_some() { return None; }
        event.text.split_once("/SKILL.md")?.0.rsplit(['/', ' ', '"', '\'']).next()?
    };
    (!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b))).then_some(name)
}

pub struct Job {
    pub job: db::Job,
    pub agent: Option<crate::model::AgentKind>,
    pub started: Option<i64>,
    pub ended: Option<i64>,
}

pub struct View {
    pub title: String,
    pub cwd: String,
    pub name: String,
    pub def: CrewDef,
    pub state: State,
    pub turns: Vec<Turn>,
    pub jobs: BTreeMap<JobId, Job>,
    job_agents: BTreeMap<JobId, crate::model::AgentKind>,
    pub cards: Vec<(i64, String, Card)>,
    pub open: Vec<(JobId, Vec<String>)>,
    /// What the roles started in the background, oldest first, with those that ended.
    pub tasks: Vec<db::Task>,
    /// Live commands/skills published by a running Coordinator process, if any.
    pub coordinator_commands: Option<Vec<super::driver::AgentCommand>>,
    /// What roles that still work become; none turns one off.
    pub next_roles: BTreeMap<String, Option<RoleDef>>,
    /// The roles that are turned off, or will be, as they become when they are turned on again.
    pub off_roles: BTreeMap<String, RoleDef>,
    /// How full the native session of each role is, as far as its agent has said it.
    pub contexts: BTreeMap<String, super::ContextUse>,
    /// What the crew goes on with by itself.
    pub goal: Option<super::later::Goal>,
    pub timers: Vec<super::later::Timer>,
    /// The tasks behind the work, and the messages whose place is not known yet.
    pub queue: super::queue::Queue,
    /// The roles that only make room in their session now, by the event it began with.
    pub rooms: BTreeMap<i64, String>,
    /// The events after which the session was Solo (true) or a crew.
    turned: Vec<(i64, bool)>,
    /// The events of commands that ran tests.
    pub(super) tests: BTreeSet<i64>,
    /// The turn the crew works on, and the last event read.
    pub now: usize,
    last: i64,
}

impl View {
    pub fn open(store: &Store, session: &str) -> Result<Self> {
        let mut view = Self { title: String::new(), cwd: String::new(), name: String::new(), def: CrewDef::built_in(), state: State::Idle,
            turns: Vec::new(), jobs: BTreeMap::new(), job_agents: BTreeMap::new(), cards: Vec::new(), open: Vec::new(), tasks: Vec::new(), coordinator_commands: None, next_roles: BTreeMap::new(), off_roles: BTreeMap::new(), contexts: BTreeMap::new(), goal: None, timers: Vec::new(), queue: Default::default(), rooms: BTreeMap::new(), turned: Vec::new(), tests: BTreeSet::new(), now: 0, last: 0 };
        view.update(store, session)?;
        Ok(view)
    }

    /// Reads what is new since the last time.
    pub fn update(&mut self, store: &Store, session: &str) -> Result<()> {
        let conn = &store.conn;
        // The state first: what led to it is written by then.
        self.state = db::state(conn, session)?;
        // frag names a new session after its first message.
        let row = store.session(session)?;
        (self.title, self.cwd) = (row.title, row.cwd);
        let (name, def, runtime): (String, String, String) = conn.query_row("SELECT name,def_json,runtime_json FROM crews WHERE session_id=?1", [session],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        (self.name, self.def) = (name, serde_json::from_str(&def)?);
        let runtime: serde_json::Value = serde_json::from_str(&runtime)?;
        self.coordinator_commands = runtime.get("coordinator_commands")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .filter(|list: &Vec<super::driver::AgentCommand>| !list.is_empty());
        self.next_roles = runtime.get("next_roles").map(|value| serde_json::from_value(value.clone())).transpose()?.unwrap_or_default();
        self.contexts = runtime.get("contexts").map(|value| serde_json::from_value(value.clone())).transpose()?.unwrap_or_default();
        self.goal = runtime.get("goal").and_then(|value| serde_json::from_value(value.clone()).ok());
        self.timers = runtime.get("timers").and_then(|value| serde_json::from_value(value.clone()).ok()).unwrap_or_default();
        self.queue = runtime.get("queue").and_then(|value| serde_json::from_value(value.clone()).ok()).unwrap_or_default();
        self.off_roles = runtime.get("off_roles").map(|value| serde_json::from_value(value.clone())).transpose()?.unwrap_or_default();
        let seen = self.last;
        for event in db::events(conn, session, self.last)? {
            self.last = event.id;
            self.add(event);
        }
        let mut times: BTreeMap<JobId, (Option<i64>, Option<i64>)> = conn.prepare_cached("SELECT ord,started_at,ended_at FROM crew_jobs WHERE session_id=?1")?
            .query_map([session], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?.collect::<rusqlite::Result<_>>()?;
        self.jobs = db::jobs(conn, session)?.into_iter().map(|job| {
            let (started, ended) = times.remove(&job.id).unwrap_or_default();
            (job.id, Job { agent: self.job_agents.get(&job.id).copied(), job, started, ended })
        }).collect();
        // The output of one that runs is written into its first event.
        if self.last != seen || self.tasks.iter().any(|task| task.state == db::TaskState::Works) { self.tasks = db::all_tasks(conn, session)?; }
        self.cards = db::cards(conn, session)?;
        self.open = db::open_items(conn, session)?;
        Ok(())
    }

    /// What the role of a job does now, or the Coordinator itself.
    pub fn doing(&self, job: Option<JobId>, now: i64) -> super::doing::Doing {
        let turn = match job {
            Some(job) => self.turns.iter().find(|turn| turn.jobs.contains(&job)),
            None => self.turns.get(self.now),
        };
        let begun = |event: &&Event| event.kind == Kind::Turn && event.job == job && event.role.as_deref().is_some_and(|role| job.is_some() || role == COORDINATOR);
        // Of its present turn only: an earlier one ended with a text and tools of its own.
        let events = turn.map_or(&[][..], |turn| turn.events.iter().rposition(|event| begun(&event)).map_or(&[][..], |at| &turn.events[at..]));
        super::doing::doing(events.iter().filter(|event| event.payload["agent"].is_null() || event.kind != Kind::Tool).filter(|event| event.job == job && (job.is_some() || event.role.as_deref() == Some(COORDINATOR))), &self.cwd, now)
    }

    /// The role that makes room in its session while no other turn runs.
    pub fn only_room(&self) -> Option<&str> {
        let role = self.rooms.values().next()?;
        let runs = |turn: &Turn| turn.events.iter().any(|event| event.kind == Kind::Turn && !turn.ended(event));
        (!self.turns.get(self.now).is_some_and(runs)).then_some(role)
    }

    /// The turns that are over, up to the first that is not. The crew does not go on with them.
    pub fn finished(&self) -> &[Turn] {
        let count = self.turns.iter().enumerate().take_while(|(at, turn)| self.is_over(*at, turn)).count();
        &self.turns[..count]
    }

    pub fn is_over(&self, at: usize, turn: &Turn) -> bool {
        let runs = |job: &JobId| self.jobs.get(job).is_none_or(|job| matches!(job.job.state, JobState::Queued | JobState::Runs | JobState::Waits));
        if !turn.taken || turn.jobs.iter().any(runs) || turn.events.iter().any(|event| event.kind == Kind::Turn && !turn.ended(event)) { return false; }
        // The Coordinator began a turn by itself first, so it still gets this message.
        let last = turn.events.iter().rfind(|event| matches!(event.kind, Kind::Turn | Kind::TurnEnd) && event.role.as_deref() == Some(COORDINATOR));
        if last.is_some_and(|event| event.payload["unsent"] == true) && !turn.messages.iter().all(|message| message.dropped) { return false; }
        // The crew has gone on to another one.
        if at != self.now { return true; }
        // Between two turns of its agents the crew still works on it, also when it waits for a quota or the user's yes.
        let last = |kinds: &[Kind]| turn.events.iter().rev().find(|event| kinds.contains(&event.kind)).map(|event| event.id);
        let answered = || last(&[Kind::Answer, Kind::Question]).is_some_and(|answer| last(&[Kind::Result]).is_none_or(|result| result < answer));
        self.cards.is_empty() && match self.state {
            State::Idle | State::NeedsYou | State::Done => true,
            // A role that only makes room does not go on with it.
            State::Works => !self.rooms.is_empty() && answered(),
            State::Waits | State::Asks => false,
            // Paused after the answer to all results, or in the middle.
            State::Paused => answered(),
        }
    }

    /// Puts an event into the turn it belongs to. The user can write while the crew still works on an earlier message.
    fn add(&mut self, event: Event) {
        // It is a turn of the agent, but none of the conversation.
        if event.kind == Kind::Turn && event.payload["room"] == true {
            self.rooms.insert(event.id, event.role.unwrap_or_default());
            return;
        }
        if event.kind == Kind::TurnEnd && event.parent.is_some_and(|start| self.rooms.remove(&start).is_some()) { return; }
        if event.kind == Kind::Command && super::progress::runs_tests(&event.text, self.cwd.as_ref()) { self.tests.insert(event.id); }
        if let (Kind::Turn, Some(job)) = (event.kind, event.job)
            && let Some(agent) = event.payload["agent"].as_str().and_then(crate::model::AgentKind::parse) {
            self.job_agents.insert(job, agent);
        }
        if let Some(now) = Turned::of(&event) { self.turned.push((event.id, now.solo)); }
        if event.kind == Kind::User {
            let comes = event.payload["comes"].as_str().map(str::to_owned);
            let added = event.payload["added"].as_str().map(str::to_owned);
            // The model that finds the place of a message takes a moment, too.
            let written = event.payload["written"].as_i64().filter(|at| event.at - at >= 60_000 && added.is_none());
            let split = event.payload["split"] == true;
            let message = Message { id: event.id, at: event.at, images: db::numbered_images(&event), text: event.text, dropped: false, comes, added, written, split };
            // It stands with the work of the turn that got it, which need not be what the Coordinator does now.
            let to = event.payload["turn"].as_i64().and_then(|id| self.turns.iter().position(|turn| turn.events.iter().any(|event| event.id == id))).unwrap_or(self.now);
            if message.added.is_some() && let Some(turn) = self.turns.get_mut(to) { return turn.messages.push(message); }
            return self.turns.push(Turn { messages: vec![message], ..Turn::default() });
        }
        if event.kind == Kind::NotSent {
            let dropped = self.turns.iter_mut().find(|turn| turn.messages.iter().any(|message| Some(message.id) == event.parent));
            if let Some(turn) = dropped {
                turn.taken = true;
                for message in &mut turn.messages { message.dropped = true; }
            }
            return;
        }
        if event.kind == Kind::Turn && event.role.as_deref() == Some(COORDINATOR) {
            if let Some(last) = event.payload["takes"].as_i64() {
                self.take(last);
            } else if event.payload["own"] == true || event.payload["command"].is_object() {
                let command = event.payload["command"].is_object();
                let messages = command.then(|| Message { id: event.id, at: event.at, text: event.text.clone(), images: Vec::new(), dropped: false, comes: None, added: None, written: None, split: false }).into_iter().collect();
                self.now = self.turns.len();
                self.turns.push(Turn { messages, taken: true, ..Turn::default() });
            }
        }
        if self.turns.is_empty() { self.turns.push(Turn { taken: true, ..Turn::default() }); }
        // A turn a retry goes on with keeps its jobs.
        let now = self.now.min(self.turns.len() - 1);
        // A subagent can outlive the turn it was started in.
        let of_subagent = event.kind == Kind::Subagent || !event.payload["agent"].is_null() && matches!(event.kind, Kind::Tool | Kind::ToolEnd);
        let at = match event.job {
            Some(job) => self.turns.iter().position(|turn| turn.jobs.contains(&job)),
            None => event.parent.filter(|_| of_subagent).and_then(|start| self.turns.iter().rposition(|turn| turn.events.iter().any(|event| event.id == start))),
        }.unwrap_or(now);
        let turn = &mut self.turns[at];
        // It was progress until it turned out to be the answer or the result.
        if let Some(said) = event.payload["said"].as_i64() { turn.events.retain(|event| event.id != said); }
        if let (Kind::Job, Some(job)) = (event.kind, event.job) { turn.jobs.push(job); }
        turn.events.push(event);
    }

    /// The Coordinator gets all messages up to `last` at once.
    fn take(&mut self, last: i64) {
        let holds = |turn: &Turn| turn.messages.iter().any(|message| message.id == last);
        let Some(at) = self.turns.iter().position(holds) else { return };
        if !self.turns[at].taken {
            let first = self.turns[..at].iter().rposition(|turn| turn.taken).map_or(0, |taken| taken + 1);
            let messages = self.turns.drain(first..=at).flat_map(|turn| turn.messages).collect();
            self.turns.insert(first, Turn { messages, taken: true, ..Turn::default() });
            self.now = first;
        } else {
            self.now = at;
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::{Value, json};

    pub(in crate::crew) fn view(events: &[(i64, Kind, &str, Value)]) -> View {
        let mut view = View { title: String::new(), cwd: String::new(), name: String::new(), def: CrewDef::built_in(), state: State::Idle,
            turns: Vec::new(), jobs: BTreeMap::new(), job_agents: BTreeMap::new(), cards: Vec::new(), open: Vec::new(), tasks: Vec::new(), coordinator_commands: None, next_roles: BTreeMap::new(), off_roles: BTreeMap::new(), contexts: BTreeMap::new(), goal: None, timers: Vec::new(), queue: Default::default(), rooms: BTreeMap::new(), turned: Vec::new(), tests: BTreeSet::new(), now: 0, last: 0 };
        for (id, kind, text, payload) in events {
            let parent = payload["parent"].as_i64();
            view.add(Event { id: *id, at: 0, kind: *kind, role: Some(COORDINATOR.into()), job: payload["job"].as_i64(), parent,
                text: text.to_string(), payload: payload.clone() });
        }
        view
    }

    fn shape(view: &View) -> Vec<(Vec<&str>, Option<&str>)> {
        view.turns.iter().map(|turn| (turn.messages.iter().map(|message| message.text.as_str()).collect(), turn.answer().map(|event| event.text.as_str()))).collect()
    }

    #[test]
    fn messages_taken_together_are_one_turn() {
        let view = view(&[(1, Kind::User, "a", json!({})), (2, Kind::Turn, "", json!({"takes": 1})), (3, Kind::User, "b", json!({})),
            (4, Kind::User, "c", json!({})), (5, Kind::Said, "x", json!({})), (6, Kind::Answer, "A", json!({})),
            (7, Kind::Turn, "", json!({"takes": 4})), (8, Kind::User, "d", json!({})), (9, Kind::Question, "B?", json!({}))]);
        assert_eq!(shape(&view), [(vec!["a"], Some("A")), (vec!["b", "c"], Some("B?")), (vec!["d"], None)]);
        assert!(!view.turns[2].taken);
    }

    #[test]
    fn a_dropped_message_stays_alone_and_a_retry_goes_on() {
        let view = view(&[(1, Kind::User, "a", json!({})), (2, Kind::NotSent, "a", json!({"parent": 1})), (3, Kind::User, "b", json!({})),
            (4, Kind::Turn, "", json!({"takes": 3})), (5, Kind::Job, "do", json!({"job": 1})), (6, Kind::User, "c", json!({})),
            (7, Kind::Turn, "", json!({"takes": 3})), (8, Kind::Answer, "B", json!({})), (9, Kind::Result, "late", json!({"job": 1}))]);
        assert_eq!(shape(&view), [(vec!["a"], None), (vec!["b"], Some("B")), (vec!["c"], None)]);
        assert!(view.turns[0].messages[0].dropped && view.turns[1].jobs == [1]);
        assert_eq!(view.turns[1].events.last().unwrap().text, "late");
    }

    #[test]
    fn a_message_the_coordinator_has_not_got_is_not_over() {
        let mut events = vec![(1, Kind::User, "a", json!({})), (2, Kind::Turn, "", json!({"takes": 1})),
            (3, Kind::TurnEnd, "", json!({"parent": 2, "unsent": true})), (4, Kind::Turn, "", json!({"own": true})), (5, Kind::TurnEnd, "", json!({"parent": 4}))];
        assert!(view(&events).finished().is_empty());
        let mut stopped = events.clone();
        stopped.push((6, Kind::NotSent, "a", json!({"parent": 1})));
        assert_eq!(view(&stopped).finished().len(), 2);
        events.extend([(6, Kind::Turn, "", json!({"takes": 1})), (7, Kind::Answer, "A", json!({})), (8, Kind::TurnEnd, "", json!({"parent": 6}))]);
        assert_eq!(view(&events).finished().len(), 2);
    }

    #[test]
    fn a_command_and_a_turn_of_its_own_stand_alone() {
        let view = view(&[(1, Kind::Notice, "hello", json!({})), (2, Kind::User, "a", json!({})), (3, Kind::Turn, "", json!({"takes": 2})),
            (4, Kind::Answer, "A", json!({})), (5, Kind::Turn, "/review now", json!({"command": {"name": "review", "args": "now"}})),
            (6, Kind::Answer, "R", json!({})), (7, Kind::Turn, "", json!({"own": true})), (8, Kind::Answer, "O", json!({}))]);
        assert_eq!(shape(&view), [(vec![], None), (vec!["a"], Some("A")), (vec!["/review now"], Some("R")), (vec![], Some("O"))]);
    }
}
