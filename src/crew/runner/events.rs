//! What the agents do: into the crew's log, the facts of the turn and the recorder.

use super::turns::{End, Item, task_name};
use super::*;
use crate::crew::def::Access;
use crate::crew::{amount, driver::{BackgroundTask, PlanStep}};
use crate::crew::flow::Input;
use crate::crew::policy::{self, OwnedKind, OwnedRequest};
use crate::crew::record::ChangedFile;
use crate::crew::report::{self, Refusal, RefusedBy};
use crate::noise;
use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Instant;

/// Bytes of a message that comes in parts.
const PARTS: usize = 100_000;
/// Bytes of what a role thinks before one step.
const THOUGHT: usize = 16 << 10;
/// Characters of a step of a plan.
const STEP: usize = 200;
/// How often an agent whose turn ended because of a refusal is told to go on.
const REFUSALS: u32 = 8;

/// How long the job of an ended task leaves Claude the time to go on by itself, in milliseconds.
const OWN_TURN: i64 = 10_000;
/// How long the agents may take to stop tasks, for all of them together.
pub(super) const STOP_LIMIT: Duration = Duration::from_secs(5);

pub(super) enum TaskWakeup {
    /// A job waited for the task. Until then it is not sent.
    Awaited { job: JobId, until: i64 },
    Notice,
}

/// How a task ended for frag.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum TaskEnd {
    /// Its agent said so, with the outcome if there is one.
    Told(Option<bool>),
    /// It is gone, or its agent is, and nobody said how it ended.
    Lost,
    /// Its agent is gone, and frag could not stop it.
    MayRun,
}

/// A task as the user reads it: its role, its id and its title.
pub(super) type TaskRef = (String, String, String);

impl Runner {
    pub(super) fn listen(&mut self) -> Result<bool> {
        let mut moved = false;
        for role in self.roles.keys().cloned().collect::<Vec<_>>() {
            for _ in 0..EVENTS {
                let live = self.live(&role);
                let Some(event) = live.events.pop_front().or_else(|| live.read()) else { break };
                // Codex tells of a new task only after the turn that started it. The agent is asked before the
                // transaction: it can take seconds to answer.
                let look = match event {
                    DriverEvent::BackgroundChanged => true,
                    DriverEvent::TurnDone { .. } => self.agent(&role) == AgentKind::Codex,
                    _ => false,
                };
                let tasks = self.live(&role).process.as_mut().filter(|_| look).map(|process| process.driver.background());
                let refresh_commands = role == COORDINATOR
                    && matches!(event, DriverEvent::Ready { .. } | DriverEvent::TurnStarted | DriverEvent::TurnDone { .. });
                let commands = self.live(&role).process.as_mut().filter(|_| refresh_commands)
                    .and_then(|process| process.driver.commands().ok()).filter(|list| !list.is_empty());
                self.atomic(|this| {
                    if let Some(commands) = commands { this.runtime.coordinator_commands = Some(commands); }
                    if let Some(tasks) = tasks { this.look_at_tasks(&role, tasks)?; }
                    this.heard(&role, event)
                })?;
                moved = true;
            }
        }
        Ok(moved)
    }

    /// The turn and the job a subagent was started in, whatever its agent does by now.
    fn origin(&self, role: &str, id: &str) -> Origin {
        let live = self.roles.get(role);
        let now = || live.and_then(|live| live.turn.as_ref()).map_or((None, None), |turn| (Some(turn.id), turn.todo.job));
        live.and_then(|live| live.subagents.get(id)).copied().unwrap_or_else(now)
    }

    /// Writes there what the subagent did.
    fn of_subagent(&self, role: &str, id: &str, kind: Kind, text: &str, payload: serde_json::Value) -> Result<()> {
        self.at_origin(role, self.origin(role, id), kind, text, payload)
    }

    fn at_origin(&self, role: &str, (turn, job): Origin, kind: Kind, text: &str, payload: serde_json::Value) -> Result<()> {
        let new = Entry::new(kind, text).role(role).job(job).with(payload);
        self.event(match turn { Some(turn) => new.parent(turn), None => new }).map(drop)
    }

    /// Their agent has ended, and they with it. `before`: at a time nobody knows, while frag did not run.
    pub(super) fn subagents_gone(&mut self, role: &str, before: bool) -> Result<()> {
        for id in self.live(role).subagents.keys().cloned().collect::<Vec<_>>() {
            self.of_subagent(role, &id, Kind::Subagent, "", json!({"native_id": id, "ended": true, "before": before}))?;
        }
        let live = self.live(role);
        live.subagents.clear();
        live.their_tools.clear();
        Ok(())
    }

    pub(super) fn heard(&mut self, role: &str, event: DriverEvent) -> Result<()> {
        if matches!(event, DriverEvent::TurnStarted | DriverEvent::Request { .. }) && self.live(role).turn.is_none() { self.woke(role)?; }
        let log = |this: &Self, kind, text: &str, payload| {
            let turn = this.roles.get(role).and_then(|live| live.turn.as_ref());
            let new = Entry::new(kind, text).role(role).job(turn.and_then(|turn| turn.todo.job)).with(payload);
            this.event(match turn { Some(turn) => new.parent(turn.id), None => new }).map(drop)
        };
        match &event {
            DriverEvent::Thinking(_) | DriverEvent::BackgroundChanged | DriverEvent::SubagentEnded { .. } | DriverEvent::TaskFinished { .. } | DriverEvent::Usage { .. } | DriverEvent::Context { .. } => {}
            // The last message is the answer, whatever it thought after that.
            other => self.thought(role, !matches!(other, DriverEvent::TurnDone { .. } | DriverEvent::Exited { .. }))?,
        }
        match event {
            DriverEvent::BackgroundChanged => return Ok(()),
            // Claude and Codex give whole parts, the other two pieces of words.
            DriverEvent::Thinking(text) => if let whole = matches!(self.agent(role), AgentKind::Claude | AgentKind::Codex) && let Some(turn) = &mut self.live(role).turn {
                if whole && !turn.thought.is_empty() && !text.trim().is_empty() { turn.thought.push_str("\n\n"); }
                if turn.thought.len() < THOUGHT { turn.thought.push_str(&text); }
            },
            DriverEvent::WokenByTask => {
                if let Some(turn) = &mut self.live(role).turn { turn.todo.info["task_wakeup"] = json!(true); }
            }
            DriverEvent::TaskTurnOver => {
                let said = self.live(role).turn.as_mut().map(Turn::take_words).unwrap_or_default();
                if says_something(&said) { log(self, Kind::Said, &said, json!({}))?; }
                let through = db::last_event(&self.store.conn, &self.session)?;
                if let Some(turn) = &mut self.live(role).turn { turn.task_through = through; }
            }
            DriverEvent::SubagentStarted { native_id, name } => {
                db::hide_native(&self.store.conn, &self.session, role, self.agent(role), &native_id)?;
                let live = self.live(role);
                let here = (live.turn.as_ref().map(|turn| turn.id), live.turn.as_ref().and_then(|turn| turn.todo.job));
                live.subagents.entry(native_id.clone()).or_insert(here);
                self.of_subagent(role, &native_id, Kind::Subagent, &name, json!({"native_id": native_id}))?;
            }
            DriverEvent::SubagentEnded { native_id, ok, tokens } => {
                self.of_subagent(role, &native_id, Kind::Subagent, "", json!({"native_id": native_id, "ended": true, "ok": ok, "tokens": tokens}))?;
                self.live(role).subagents.remove(&native_id);
            }
            DriverEvent::ProtocolError(error) => {
                log(self, Kind::Error, &error, json!({}))?;
                if let Some(turn) = &mut self.live(role).turn { turn.failure = error; }
            }
            DriverEvent::Notice(text) => log(self, Kind::Notice, &text, json!({}))?,
            DriverEvent::ToolStart { id, name, summary, agent } => {
                self.said_so_far(role)?;
                let own = agent.is_none();
                match agent {
                    Some(agent) => {
                        self.of_subagent(role, &agent, Kind::Tool, &summary, json!({"id": id, "name": name, "agent": agent}))?;
                        // It can end after the subagent.
                        let origin = self.origin(role, &agent);
                        self.live(role).their_tools.insert(id.clone(), (agent, origin));
                    }
                    None => log(self, Kind::Tool, &summary, json!({"id": id, "name": name}))?,
                }
                if let Some(turn) = &mut self.live(role).turn {
                    if crate::crew::calls::is_tool(&name) { turn.crew_calls.insert(id.clone()); }
                    if own { turn.own_tools.insert(id.clone()); }
                    turn.tools.insert(id);
                }
            }
            DriverEvent::ToolEnd { id, ok, summary } => {
                match self.live(role).their_tools.remove(&id) {
                    Some((agent, origin)) => {
                        crate::crew::calls::take_back(&self.store.conn, &self.session, &id)?;
                        self.at_origin(role, origin, Kind::ToolEnd, &summary, json!({"id": id, "ok": ok, "agent": agent}))?;
                    }
                    None => log(self, Kind::ToolEnd, &summary, json!({"id": id, "ok": ok}))?,
                }
                if let Some(turn) = &mut self.live(role).turn {
                    turn.crew_calls.remove(&id);
                    turn.tools.remove(&id);
                }
            }
            DriverEvent::TaskOutput { id, delta } => {
                if let Some(task) = self.live(role).tasks.get_mut(&id) {
                    task.tail.push_str(db::task_tail(&delta));
                    task.tail = db::task_tail(&task.tail).into();
                    let (start, tail) = (task.event, task.tail.clone());
                    db::update_task_tail(&self.store.conn, &self.session, start, &tail)?;
                }
            }
            DriverEvent::TaskFinished { id, line, ok, exit, tail } => self.task_finished(role, &id, &line, ok, exit, &tail)?,
            DriverEvent::CommandEnd { line, exit, tail } => self.command_ended(role, &line, exit, &tail, None)?,
            DriverEvent::FileChange { path } => {
                log(self, Kind::File, &path, json!({}))?;
                let path = self.recorder.cwd().join(path);
                let Some(turn) = &mut self.live(role).turn else { return Ok(()) };
                turn.named.insert(path.clone());
                let job = turn.todo.job;
                if !self.is_helper(&path) && !self.recorder.follows(&path) {
                    self.update_seen(role, job, |seen| if !seen.facts.outside.contains(&path) { seen.facts.outside.push(path); })?;
                }
            }
            DriverEvent::Message(text) => {
                let Some(turn) = &mut self.live(role).turn else { return Ok(()) };
                turn.parts.clear();
                // Only the last message counts as the answer, and it is not known before the end.
                let earlier = std::mem::replace(&mut turn.text, text.clone());
                let told = if earlier == text { Some(0) } else { turn.said.take() };
                if told.is_none() && says_something(&earlier) { log(self, Kind::Said, &earlier, json!({}))?; }
            }
            DriverEvent::TextDelta(text) => {
                if let Some(turn) = &mut self.live(role).turn && turn.parts.len() + text.len() <= PARTS { turn.parts.push_str(&text); }
            }
            DriverEvent::Refused { what, reason } => {
                let Some(turn) = &mut self.live(role).turn else { return Ok(()) };
                if let Some(at) = turn.told.iter().position(|told| *told == reason) {
                    turn.told.remove(at);
                } else {
                    // Copilot holds to these two rules of frag itself.
                    let by = match &*reason { policy::NO_ROOT => RefusedBy::Frag(reason), policy::READ_ONLY => RefusedBy::Access, _ => RefusedBy::Agent(reason) };
                    self.refused(role, &what, by)?;
                }
            }
            DriverEvent::Usage { new, cached, out } => {
                let tokens = crate::crew::Tokens { new, cached, out };
                match &mut self.live(role).turn {
                    Some(turn) => turn.tokens += tokens,
                    None => self.count_tokens(role, tokens)?,
                }
            }
            DriverEvent::Plan(steps) => {
                let steps: Vec<PlanStep> = steps.into_iter().map(|step| PlanStep { text: report::clip(&report::flat(&step.text), STEP), ..step }).collect();
                let Some(turn) = self.live(role).turn.as_mut().filter(|turn| turn.plan != steps) else { return Ok(()) };
                turn.plan.clone_from(&steps);
                log(self, Kind::Plan, "", json!({"steps": steps}))?;
            }
            DriverEvent::Context { used, size } => if self.in_own_session(role) {
                let context = self.runtime.contexts.entry(role.to_owned()).or_default();
                context.used = Some(used);
                context.size = size.or(context.size);
            },
            DriverEvent::Compacted { before, after } => self.made_room(role, before, after)?,
            DriverEvent::SubagentUsage { native_id, tokens } => self.subagent_usage(role, &native_id, tokens)?,
            DriverEvent::RateLimited { resets_at } => {
                if let Some(turn) = &mut self.live(role).turn { turn.limit = Some(resets_at); }
            }
            DriverEvent::Request { id, request, escalated } => self.request(role, id, request, escalated)?,
            DriverEvent::PermissionCancelled { id } => {
                self.live(role).commands.retain(|command| command.request != id);
                if let Some(turn) = &mut self.live(role).turn {
                    turn.left.remove(&id);
                    if let Some(open) = turn.requests.remove(&id) {
                        turn.not_run.insert(requests::describe(&open.request));
                        self.withdraw(&open)?;
                    }
                }
            }
            DriverEvent::Answered { id } => self.delivered(role, &id)?,
            DriverEvent::Runs { id } => {
                if let Some(left) = self.live(role).turn.as_mut().and_then(|turn| turn.left.remove(&id)) {
                    self.approved(role, &id, &left.request, left.paths)?;
                    self.name_task(role, &id)?;
                }
            }
            DriverEvent::TurnDone { text, refused, cut } => {
                if let Some(turn) = &mut self.live(role).turn { turn.cut |= cut; }
                return self.turn_done(role, text, refused);
            }
            DriverEvent::Exited { code, error } => {
                let code = code.map_or_else(String::new, |code| format!(" (exit {code})"));
                // frag ends a process that breaks the protocol: then its last words are only the signal.
                let failure = self.live(role).turn.as_ref().map(|turn| turn.failure.clone()).filter(|failure| !failure.is_empty());
                let reasons = failure.into_iter().chain(error).collect::<Vec<_>>().join("; ");
                let why = format!("the agent ended{code}: {}", if reasons.is_empty() { "it gave no reason" } else { &reasons });
                self.close(role)?;
                if self.live(role).turn.is_none() { log(self, Kind::Error, &why, json!({}))?; }
                return self.end_turn(role, End::Broken(why));
            }
            DriverEvent::Unasked(rules) => {
                let agent = self.agent(role);
                let news: Vec<String> = rules.into_iter().filter(|rule| self.unasked.insert((agent, rule.clone()))).collect();
                if !news.is_empty() {
                    let text = format!("{} runs this without asking frag, whatever the mode: {}", agent.name(), news.join(", "));
                    // A process before this one can have said it.
                    let told: bool = self.store.conn.query_row("SELECT EXISTS(SELECT 1 FROM crew_events WHERE session_id=?1 AND kind='notice' AND text=?2)",
                        [&self.session, &text], |row| row.get(0))?;
                    if !told { self.event(Entry::new(Kind::Notice, &text))?; }
                }
            }
            DriverEvent::Added(has) => self.added(role, has)?,
            DriverEvent::Ready { .. } | DriverEvent::TurnStarted => {}
        }
        if let Some(turn) = &mut self.live(role).turn { turn.silent = 0; }
        Ok(())
    }

    /// Work goes on after the last message, so whoever watches reads it now.
    fn said_so_far(&mut self, role: &str) -> Result<()> {
        let said = self.live(role).turn.as_ref().filter(|turn| !turn.text.trim().is_empty() && turn.said.is_none()).map(|turn| (turn.text.clone(), turn.id, turn.todo.job));
        let Some((text, id, job)) = said else { return Ok(()) };
        let said = self.event(Entry::new(Kind::Said, &text).role(role).job(job).parent(id))?;
        if let Some(turn) = &mut self.live(role).turn { turn.said = Some(said); }
        Ok(())
    }

    /// Writes down what a role has thought, once something else follows. `goes_on`: what it said before that is not its last word.
    pub(super) fn thought(&mut self, role: &str, goes_on: bool) -> Result<()> {
        let Some(turn) = self.live(role).turn.as_mut().filter(|turn| !turn.thought.is_empty()) else { return Ok(()) };
        let (text, id, job) = (report::clip(std::mem::take(&mut turn.thought).trim(), THOUGHT), turn.id, turn.todo.job);
        if text.is_empty() { return Ok(()); }
        if goes_on { self.said_so_far(role)?; }
        self.event(Entry::new(Kind::Thinking, &text).role(role).job(job).parent(id)).map(drop)
    }

    /// Whether its process has the session of the role, not that of one job with another agent.
    fn in_own_session(&self, role: &str) -> bool {
        self.roles.get(role).and_then(|live| live.process.as_ref()).is_some_and(|process| process.alternate_job.is_none())
    }

    /// The agent has summed up its session. Only the user is told: no role has to do anything about it.
    fn made_room(&mut self, role: &str, before: Option<u64>, after: Option<u64>) -> Result<()> {
        let now = (self.clock)();
        let own = self.in_own_session(role);
        let known = self.runtime.contexts.get(role).filter(|_| own).and_then(|context| context.used);
        let before = before.or(known);
        if own {
            let context = self.runtime.contexts.entry(role.to_owned()).or_default();
            (context.used, context.room_at) = (after, Some(now));
        }
        if let Some(turn) = &mut self.live(role).turn { turn.made_room = true; }
        let sizes = match (before.map(amount), after.map(amount)) {
            (Some(before), Some(after)) => format!(" · {before} → {after}"),
            (Some(before), None) => format!(" · it held {before}"),
            (None, Some(after)) => format!(" · {after} left"),
            (None, None) => String::new(),
        };
        self.event(Entry::new(Kind::Notice, &format!("{} made room in its context{sizes}", self.speaker(role))).role(role)).map(drop)
    }

    fn subagent_usage(&mut self, role: &str, native_id: &str, tokens: crate::crew::Tokens) -> Result<()> {
        let (job, parent) = db::subagent_origin(&self.store.conn, &self.session, role, native_id)?;
        if let Some(turn) = &mut self.live(role).turn
            && (Some(turn.id) == parent || job.is_some() && turn.todo.job == job)
        {
            turn.tokens += tokens;
            return Ok(());
        }
        self.count_tokens(role, tokens)?;
        if let Some(id) = job {
            let mut seen = db::job(&self.store.conn, &self.session, id)?.seen;
            seen.tokens += tokens;
            db::set_seen(&self.store.conn, &self.session, id, &seen)?;
        }
        Ok(())
    }

    /// An agent works without being asked, for example because a task in the background ended. It goes on with a
    /// job only when all that job waited for has ended.
    fn woke(&mut self, role: &str) -> Result<()> {
        let wakeup = self.live(role).task_wakeup.take();
        let ready = self.flow.ready().filter(|id| self.flow.job(*id).is_some_and(|job| job.role == role));
        let ready = match wakeup {
            Some(TaskWakeup::Awaited { job, .. }) => ready.filter(|id| *id == job),
            Some(TaskWakeup::Notice) => None,
            None => ready,
        };
        let ready = if let Some(job) = ready {
            let tasks = db::all_tasks(&self.store.conn, &self.session)?;
            let unknown = self.flow.ended_tasks(job).iter().any(|name| name.split_once(':').is_some_and(|(_, id)|
                tasks.iter().rev().find(|task| task.role == role && task.job == Some(job) && task.native_id == id)
                    .is_none_or(|task| task.state == db::TaskState::Unknown)));
            // One that was only paused, or waited for a quota, is not what the agent goes on with.
            let awaited = self.flow.ended_tasks(job).iter().any(|name| name.contains(':'));
            (!unknown && awaited && self.can_take(role, Some(job))).then_some(job)
        } else { None };
        let (item, todo) = match ready {
            Some(id) => {
                self.flow.apply(Input::Woke(Some(id)))?;
                db::set_job(&self.store.conn, &self.session, id, db::JobState::Runs)?;
                (Item::Job(id), self.job_input(id)?)
            }
            _ if role == COORDINATOR && wakeup.is_none() && self.can_take(role, None) && self.flow.apply(Input::Woke(None)).is_ok() => (Item::Lead, Todo::default()),
            _ => (Item::Own, Todo { info: json!({"task_wakeup": wakeup.is_some()}), ..Todo::default() }),
        };
        let id = self.event(Entry::new(Kind::Turn, &todo.text).role(role).job(todo.job).with(json!({"own": item == Item::Own})))?;
        let seen = self.seen(role, item)?;
        self.live(role).turn = Some(Turn::new(id, item, todo, seen));
        self.open_turn(role, id)?;
        if self.halted.is_none() { return Ok(()); }
        // A paused crew does not work.
        let role = role.to_owned();
        self.after_commit(move |this| this.interrupt_role(&role))
    }

    /// Whether Claude has still time to go on with this job by itself, because the task it waited for has ended.
    pub(super) fn begins_itself(&self, job: JobId) -> bool {
        let Some(role) = self.flow.job(job).map(|job| &job.role) else { return false };
        self.can_take(role, Some(job))
            && matches!(self.roles[role].task_wakeup, Some(TaskWakeup::Awaited { job: woken, until }) if woken == job && (self.clock)() < until)
    }

    fn task_finished(&mut self, role: &str, id: &str, line: &str, ok: Option<bool>, exit: Option<i32>, tail: &str) -> Result<()> {
        let live = self.live(role);
        let runs = live.tasks.contains_key(id);
        let known = live.tasks.get(id).or_else(|| live.finished_tasks.iter().rev().find(|task| task.id == id)).map(|task| (task.event, task.job));
        let job = known.map_or_else(|| live.turn.as_ref().and_then(|turn| turn.todo.job), |(_, job)| job);
        if let Some(exit) = exit {
            self.command_ended(role, line, exit, tail, Some(id))?;
        } else {
            if let Some((start, _)) = known.filter(|_| !tail.is_empty()) {
                db::update_task_tail(&self.store.conn, &self.session, start, db::task_tail(tail))?;
            }
            // One that runs still leaves its failure when it ends below.
            if ok == Some(false) && !runs { self.leave_open(role, job, id, format!("background task '{line}' failed"))?; }
        }
        let Some(task) = self.live(role).tasks.remove(id) else { return Ok(()) };
        if matches!(self.agent(role), AgentKind::Claude | AgentKind::Copilot) && ok.is_some() {
            let name = task_name(role, id);
            let awaited = self.flow.waits().into_iter().find(|(_, waits)| *waits == name);
            let until = (self.clock)() + OWN_TURN;
            let live = self.live(role);
            if live.turn.is_none() {
                live.task_wakeup = Some(awaited.map_or(TaskWakeup::Notice, |(job, _)| TaskWakeup::Awaited { job, until }));
            } else if role == COORDINATOR {
                // The agent can begin another turn for it when this one has ended.
                live.task_wakeup = Some(TaskWakeup::Notice);
            }
        }
        self.task_ended(role, task, TaskEnd::Told(ok))
    }

    fn turn_done(&mut self, role: &str, text: String, refused: bool) -> Result<()> {
        let stopped = self.flow.stopped();
        let Some(turn) = &mut self.live(role).turn else { return Ok(()) };
        // The error of a turn that failed takes no word of it away.
        let progress = if !text.trim().is_empty() && text == turn.failure && turn.last_words() != text { turn.take_words() } else { String::new() };
        // The log may have its last message already, and only that one.
        if !text.trim().is_empty() && text.trim() != turn.text.trim() { (turn.text, turn.said) = (text, None); }
        let (id, job) = (turn.id, turn.todo.job);
        if says_something(&progress) { self.event(Entry::new(Kind::Said, &progress).role(role).job(job).parent(id))?; }
        let Some(turn) = &mut self.live(role).turn else { return Ok(()) };
        let whole = !turn.cut && turn.limit.is_none() && turn.crew_calls.is_empty();
        // Antigravity and Copilot end at a refusal; the reason goes with their next message.
        if refused && whole && turn.item != Some(Item::Own) && turn.refusals < REFUSALS && !stopped {
            turn.refusals += 1;
            let text = noise::crew_note("Go on without what was refused. If that is not possible, end and say what you could not do.");
            let (id, role) = (turn.id, role.to_owned());
            return self.after_commit(move |this| {
                let Err(error) = this.send_more(&role, id, text) else { return Ok(()) };
                if is_lost(&error) { return Err(error); }
                this.close(&role)?;
                this.end_turn(&role, End::Broken(format!("{error:#}")))
            });
        }
        let end = if turn.cut && !stopped && turn.limit.is_none() && turn.failure.is_empty() {
            turn.failure = "the turn was interrupted".into();
            self.event(Entry::new(Kind::Notice, "The turn was interrupted.").role(role).job(job).parent(id))?;
            End::Interrupted
        } else { End::Done };
        self.end_turn(role, end)
    }

    pub(super) fn refused(&mut self, role: &str, what: &str, by: RefusedBy) -> Result<()> {
        self.record_refusal(role, what, by, json!({}))
    }

    /// Driver requests label subagents in the note. Require a matching driver event before using that label.
    pub(super) fn refused_request(&mut self, role: &str, what: &str, by: RefusedBy, request: &OwnedRequest) -> Result<()> {
        let origin = match request.agent_note.as_deref().and_then(|note| note.strip_prefix("Subagent ")) {
            Some(claim) => db::events(&self.store.conn, &self.session, 0)?.into_iter().rev()
                .find(|event| event.kind == Kind::Subagent && event.payload["ended"].is_null() && event.role.as_deref() == Some(role)
                    && (claim == event.text || claim.strip_prefix(&event.text).is_some_and(|rest| rest.starts_with(": "))))
                .map_or_else(|| json!({}), |child| json!({"origin": "subagent", "subagent": child.payload["native_id"]})),
            None if matches!(request.kind, OwnedKind::Unknown) => json!({}),
            None => json!({"origin": "parent"}),
        };
        if let Some(turn) = &mut self.live(role).turn { turn.not_run.insert(what.into()); }
        self.record_refusal(role, what, by, origin)
    }

    fn record_refusal(&mut self, role: &str, what: &str, by: RefusedBy, mut payload: serde_json::Value) -> Result<()> {
        let id = self.roles.get(role).and_then(|live| live.turn.as_ref()).map(|turn| (turn.id, turn.todo.job));
        let Some((id, job)) = id else { return Ok(()) };
        payload["by"] = json!(by);
        self.event(Entry::new(Kind::Refused, what).role(role).job(job).parent(id).with(payload))?;
        self.update_seen(role, job, |seen| seen.facts.refused.push(Refusal { what: what.into(), by, solved: false }))
    }

    fn look_at_tasks(&mut self, role: &str, tasks: Result<Vec<BackgroundTask>>) -> Result<()> {
        let now = match tasks {
            Ok(now) => now,
            Err(error) => {
                self.event(Entry::new(Kind::Error, &format!("no list of the background tasks: {error:#}")).role(role))?;
                return Ok(());
            }
        };
        for row in now.iter().filter(|task| task.running) {
            let Live { tasks, turn, commands, .. } = self.live(role);
            let Some(task) = tasks.get_mut(&row.id).filter(|task| task.title != row.title) else { continue };
            task.title.clone_from(&row.title);
            // Claude can name a task by its description first, which fits no command.
            if task.command.is_none() && turn.as_ref().is_some_and(|turn| Some(turn.id) == task.origin) {
                task.command = command_of(commands, &row.title).map(|at| commands.remove(at));
            }
            let (start, command) = (task.event, json!(task.command));
            db::update_task_line(&self.store.conn, &self.session, start, &row.title, &command)?;
        }
        // What frag has read of the end of a task says more than the list.
        let coming: BTreeSet<String> = self.live(role).events.iter().filter_map(|event| match event {
            DriverEvent::TaskFinished { id, .. } => Some(id.clone()),
            _ => None,
        }).collect();
        let running = |id: &str| coming.contains(id) || now.iter().any(|task| task.id == id && task.running);
        let ended: Vec<String> = self.live(role).tasks.keys().filter(|id| !running(id)).cloned().collect();
        for id in ended {
            let ok = now.iter().find(|task| task.id == id).and_then(|task| task.ok);
            let end = if ok.is_some() { TaskEnd::Told(ok) } else { TaskEnd::Lost };
            if let Some(task) = self.live(role).tasks.remove(&id) { self.task_ended(role, task, end)?; }
        }
        let new: Vec<_> = now.into_iter().filter(|task| task.running && !self.live(role).tasks.contains_key(&task.id)).collect();
        let alone = new.len() == 1;
        for task in new { self.start_task(role, task, alone)?; }
        Ok(())
    }

    /// The task belongs to the turn that runs now, and to its job. `alone`: no other one is new.
    fn start_task(&mut self, role: &str, task: BackgroundTask, alone: bool) -> Result<()> {
        let agent = self.agent(role);
        let live = self.live(role);
        let (origin, job) = live.turn.as_ref().map_or((None, None), |turn| (Some(turn.id), turn.todo.job));
        let command = command_of(&live.commands, &task.title)
            // Claude names a task by its description. With only one command it can be no other.
            .or_else(|| (agent == AgentKind::Claude && alone && live.commands.len() == 1
                && live.turn.as_ref().is_none_or(|turn| turn.left.is_empty())).then_some(0))
            .map(|at| live.commands.remove(at));
        let mut running = RunningTask { event: 0, id: task.id, title: task.title, origin, job, command, saw_result: false, tail: String::new() };
        let entry = Entry::new(Kind::Tool, &running.title).role(role).job(job).with(json!({"background_task": running}));
        running.event = self.event(match origin { Some(origin) => entry.parent(origin), None => entry })?;
        self.live(role).tasks.insert(running.id.clone(), running);
        self.update_background(role, job)
    }

    /// Claude can tell of a task before frag knows that its command was let through.
    fn name_task(&mut self, role: &str, request: &str) -> Result<()> {
        let Live { tasks, turn, commands, .. } = self.live(role);
        let Some(at) = commands.iter().position(|command| command.request == request) else { return Ok(()) };
        let origin = turn.as_ref().map(|turn| turn.id);
        let Some(task) = tasks.values_mut().find(|task| task.command.is_none() && task.origin == origin && commands[at].matches(&task.title)) else { return Ok(()) };
        task.command = Some(commands.remove(at));
        let (start, title, command) = (task.event, task.title.clone(), json!(task.command));
        db::update_task_line(&self.store.conn, &self.session, start, &title, &command)
    }

    fn task_ended(&mut self, role: &str, task: RunningTask, end: TaskEnd) -> Result<()> {
        let ok = match end { TaskEnd::Told(ok) => ok, _ => None };
        let name = task_name(role, &task.id);
        let awaited = self.flow.waits().iter().any(|(_, waits)| *waits == name);
        self.flow.apply(Input::TaskEnded { task: name })?;
        if let Some(turn) = &mut self.live(role).turn && (Some(turn.id) == task.origin || task.job.is_some() && task.job == turn.todo.job) {
            turn.ended_tasks.insert(task.id.clone());
        }
        for turn in self.roles.values_mut().filter_map(|live| live.turn.as_mut()).filter(|turn| Some(turn.id) != task.origin) {
            turn.of_others.extend(task.paths().iter().cloned());
        }
        // The role itself sees the end of a command in the turn that started it, but only if there was one.
        let in_turn = matches!(end, TaskEnd::Told(_)) && task.origin.is_some() && self.live(role).turn.as_ref().map(|turn| turn.id) == task.origin;
        let entry = Entry::new(Kind::ToolEnd, &task.title).role(role).job(task.job)
            .with(json!({"background_ended": task.id, "background_start": task.event, "ok": ok, "in_turn": in_turn, "may_run": end == TaskEnd::MayRun}));
        self.event(match task.origin { Some(origin) => entry.parent(origin), None => entry })?;
        self.record_task(role, &task)?;
        // Agy lists each command as a task, also one that never ran. That it was refused is a point of its own.
        let never_ran = in_turn && self.live(role).turn.as_ref().is_some_and(|turn| turn.not_run.contains(&task.title));
        if ok == Some(false) && !task.saw_result && !never_ran {
            self.leave_open(role, task.job, &task.id, format!("background task '{}' failed", task.title))?;
        }
        self.update_background(role, task.job)?;
        if !awaited && !in_turn {
            let what = match ok { Some(true) => "succeeded", Some(false) => "failed", None => "has an unknown outcome" };
            self.notice(&format!("The background task '{}' of {} {what}.", task.title, self.def.called(role)))?;
        }
        // Claude tells the result of the command only after that.
        if !task.saw_result {
            let recent = &mut self.live(role).finished_tasks;
            if recent.len() >= EVENTS { recent.pop_front(); }
            recent.push_back(task);
        }
        Ok(())
    }

    /// What a task changed after the turn that started it goes to the job of that turn.
    fn record_task(&mut self, role: &str, task: &RunningTask) -> Result<()> {
        if !self.recorder.open_turns().contains(&task.event) { return Ok(()); }
        let (role, id, turn, job) = (role.to_owned(), task.event, task.origin.unwrap_or_default(), task.job);
        let named: BTreeSet<PathBuf> = task.paths().iter().cloned().collect();
        self.with_record(move |recorder| recorder.end(id), move |this, changes| {
            let mut files = match changes {
                Ok((files, _)) => files,
                Err(error) => {
                    let text = format!("frag could not record the changes of a background task: {error:#}");
                    return this.event(Entry::new(Kind::Error, &text).role(&role).job(job).parent(turn)).map(drop);
                }
            };
            // Others worked meanwhile. Only what the command names is its own.
            files.retain(|file| this.names(&named, &file.path));
            if files.is_empty() { return Ok(()); }
            let text = files.iter().map(|file| format!("{} {} +{} -{}", file.status, file.path.display(), file.added, file.removed))
                .collect::<Vec<_>>().join("\n");
            this.event(Entry::new(Kind::Changes, &text).role(&role).job(job).parent(turn).with(json!({"files": files, "snapshot": id})))?;
            let no_tests = this.no_tests(&role, &files);
            this.tell_no_tests(&role, &no_tests)?;
            this.update_seen(&role, job, |seen| {
                seen.facts.no_tests.extend(no_tests);
                seen.facts.no_tests.sort();
                seen.facts.no_tests.dedup();
                seen.facts.changes(files, Vec::new());
            })
        })
    }

    /// The files of the project that a role which may only change tests should not have changed.
    pub(super) fn no_tests(&self, role: &str, files: &[ChangedFile]) -> Vec<PathBuf> {
        if self.def.roles.get(role).is_none_or(|role| role.access != Access::Tests) { return Vec::new(); }
        files.iter().map(|file| &file.path).filter(|path| path.strip_prefix(self.recorder.project()).is_ok_and(|path| !policy::test_file(path))).cloned().collect()
    }

    /// Tells the user of such files at once. The Coordinator reads of them in the result.
    pub(super) fn tell_no_tests(&self, role: &str, files: &[PathBuf]) -> Result<()> {
        if files.is_empty() { return Ok(()); }
        let names = files.iter().map(|path| path.strip_prefix(self.recorder.project()).unwrap_or(path).display().to_string()).collect::<Vec<_>>().join(", ");
        self.event(Entry::new(Kind::Notice, &format!("{} may only change tests, but changed {names}.", self.speaker(role))).role(role)).map(drop)
    }

    /// Whether a file outside the project is only a help for the work: one in a folder for temporary files, or in an agent's
    /// home. The settings of an agent are no such thing.
    fn is_helper(&self, path: &Path) -> bool {
        const SETTINGS: &[&str] = &["settings.json", "settings.local.json", "config.toml", "mcp_config.json", "hooks.json", "CLAUDE.md", "AGENTS.md", "GEMINI.md",
            "config.json", "mcp-config.json", "permissions-config.json", "copilot-instructions.md"];
        let settings = || path.file_name().and_then(|name| name.to_str()).is_some_and(|name| SETTINGS.contains(&name));
        let agents = || AgentKind::ALL.into_iter().any(|agent| path.starts_with(self.paths.agent_root(agent))) && !settings();
        let temporary = || !path.starts_with(&self.paths.home) && (path.starts_with("/tmp") || path.starts_with(std::env::temp_dir()));
        !path.starts_with(self.recorder.project()) && (temporary() || agents())
    }

    /// Whether `paths` name this file, or a folder inside the project that holds it.
    pub(super) fn names(&self, paths: &BTreeSet<PathBuf>, file: &Path) -> bool {
        file.ancestors().any(|path| paths.contains(path) && !self.recorder.project().starts_with(path))
    }

    /// The tasks a turn started that still run and may change files, by their events.
    pub(super) fn tasks_of(&self, role: &str, turn: i64) -> Vec<i64> {
        self.roles.get(role).into_iter().flat_map(|live| live.tasks.values())
            .filter(|task| task.origin == Some(turn) && !task.paths().is_empty()).map(|task| task.event).collect()
    }

    pub(super) fn paths_of_other_tasks(&self, turn: i64) -> Vec<PathBuf> {
        self.roles.values().flat_map(|live| live.tasks.values()).filter(|task| task.origin != Some(turn))
            .flat_map(|task| task.paths().iter().cloned()).collect()
    }

    fn update_background(&mut self, role: &str, job: Option<JobId>) -> Result<()> {
        // Tasks of no job are none of its last one's.
        if job.is_none() && role != COORDINATOR { return Ok(()); }
        let tasks = self.background_for(role, job);
        self.update_seen(role, job, |seen| seen.facts.background = tasks)
    }

    pub(super) fn background_for(&self, role: &str, job: Option<JobId>) -> Vec<String> {
        self.roles.get(role).into_iter().flat_map(|live| live.tasks.values())
            .filter(|task| task.job == job).map(|task| task.title.clone()).collect()
    }

    pub(super) fn awaits_task(&self, role: &str, job: JobId, turn: &Turn, task: &str) -> bool {
        turn.ended_tasks.contains(task) || self.roles.get(role)
            .and_then(|live| live.tasks.get(task)).is_some_and(|running| running.job == Some(job))
    }

    /// Without those whose end frag has read but not looked at yet.
    pub(super) fn running_tasks(&self) -> Vec<TaskRef> {
        self.roles.iter().flat_map(|(role, live)| live.tasks.values().filter(|task| !live.told_the_end(&task.id)).map(move |task|
            (role.clone(), task.id.clone(), task.title.clone()))).collect()
    }

    fn task_text(&self, (role, id, title): &TaskRef) -> String { format!("{}:{} ({})", self.def.called_first(role), report::flat(id), report::flat(title)) }

    pub(super) fn task_names(&self, tasks: &[TaskRef]) -> String { tasks.iter().map(|task| self.task_text(task)).collect::<Vec<_>>().join(", ") }

    /// The tasks that could not be stopped, with the reasons.
    pub(super) fn still_run(&self, left: &[(TaskRef, String)]) -> String {
        left.iter().map(|(task, why)| format!("{}: {}", self.task_text(task), report::flat(why))).collect::<Vec<_>>().join("; ")
    }

    /// One that has ended already is stopped.
    pub(super) fn stop_task(&mut self, role: &str, id: &str) -> Result<()> {
        if !self.roles.get(role).is_some_and(|live| live.tasks.contains_key(id)) {
            let tasks = db::all_tasks(&self.store.conn, &self.session)?;
            let ended = tasks.iter().rev().find(|task| task.role == role && task.native_id == id)
                .with_context(|| format!("no background task {}:{id}", self.def.called_first(role)))?;
            ensure!(!ended.may_run, "background task {}:{id} may still run, but its agent has ended and frag cannot stop it", self.def.called_first(role));
            return Ok(());
        }
        let tasks: Vec<TaskRef> = self.running_tasks().into_iter().filter(|task| task.0 == role && task.1 == id).collect();
        // The user's command ends when the agent has answered.
        let command = self.command.take();
        self.after_commit(move |this| {
            let left = this.stop_tasks(&tasks, Instant::now() + STOP_LIMIT);
            this.end_command(command, if left.is_empty() { Ok(()) } else { Err(anyhow!("could not stop {}", this.still_run(&left))) })
        })
    }

    /// Lets the agents stop these tasks and gives those that may go on, with the reason.
    pub(super) fn stop_tasks(&mut self, tasks: &[TaskRef], end: Instant) -> Vec<(TaskRef, String)> {
        let mut left = Vec::new();
        for task in tasks {
            let limit = end.saturating_duration_since(Instant::now());
            let Some(process) = &mut self.live(&task.0).process else { continue };
            let stopped = if limit.is_zero() { Err(anyhow!("no time was left to stop it")) } else { process.driver.stop_background(&task.1, limit) };
            if let Err(error) = stopped { left.push((task.clone(), format!("{error:#}"))); }
        }
        left
    }

    /// The end of a user's command that waited for an agent.
    pub(super) fn end_command(&mut self, command: Option<i64>, outcome: Result<()>) -> Result<()> {
        let Some(command) = command else { return Ok(()) };
        self.atomic(|this| db::finish(&this.store.conn, command, &outcome))
    }

    /// The process of the role is gone. `left`: the tasks it could not stop.
    pub(super) fn close_tasks(&mut self, role: &str, left: &[(TaskRef, String)]) -> Result<()> {
        for task in std::mem::take(&mut self.live(role).tasks).into_values() {
            let (id, job) = (task.id.clone(), task.job);
            let left = left.iter().find(|(task, _)| task.1 == id);
            self.task_ended(role, task, if left.is_some() { TaskEnd::MayRun } else { TaskEnd::Lost })?;
            if let Some(((_, _, title), why)) = left {
                self.leave_open(role, job, &id, format!("background task '{title}' may still run, frag could not stop it: {why}"))?;
            }
        }
        self.live(role).finished_tasks.clear();
        self.live(role).task_wakeup = None;
        Ok(())
    }

    /// The group was stopped, but an agent may have launched a detached task. Without
    /// its confirmation we cannot tell the user that such a task stopped.
    pub(super) fn recover_tasks(&mut self) -> Result<()> {
        let mut running = BTreeMap::new();
        for event in db::events(&self.store.conn, &self.session, 0)? {
            let Some(role) = event.role else { continue };
            if event.kind == Kind::Subagent && let Some(id) = event.payload["native_id"].as_str() {
                let works = &mut self.live(&role).subagents;
                if event.payload["ended"] == true { works.remove(id); } else { works.entry(id.into()).or_insert((event.parent, event.job)); }
            } else if let Some(task) = event.payload.get("background_task") {
                let task = RunningTask { event: event.id, ..serde_json::from_value(task.clone())? };
                running.insert((role, task.id.clone()), task);
            } else if let Some(id) = event.payload["background_ended"].as_str()
                && let Some(task) = running.remove(&(role.clone(), id.to_owned()))
            {
                // frag may have been killed before it had looked at what the task changed.
                self.record_task(&role, &task)?;
            }
        }
        for role in self.roles.keys().cloned().collect::<Vec<_>>() { self.subagents_gone(&role, true)?; }
        for ((role, id), task) in running {
            let why = format!("background task '{}' may still run. The {} ended before its agent confirmed the stop.", task.title, self.def.whole());
            let job = task.job;
            self.task_ended(&role, task, TaskEnd::MayRun)?;
            self.leave_open(&role, job, &id, why)?;
        }
        Ok(())
    }

    pub(super) fn command_allowed(&mut self, role: &str, id: &str, request: &OwnedRequest, paths: &[PathBuf]) {
        let OwnedKind::Command(line) = &request.kind else { return };
        self.live(role).commands.push(AllowedCommand { request: id.into(), line: line.clone(), cwd: request.cwd.clone(), note: request.agent_note.clone(), paths: paths.to_vec() });
    }

    /// The result of a command goes to the turn that started it. The agents name it only by its line.
    fn command_ended(&mut self, role: &str, line: &str, exit: i32, tail: &str, native_id: Option<&str>) -> Result<()> {
        enum From { Running(String), Finished(usize), Turn(usize) }
        // What no job started counts for the last one of the role.
        let last_job = self.last_job(role)?;
        let live = self.live(role);
        let running = live.tasks.iter().filter(|(_, task)| native_id.map_or_else(|| !task.saw_result && task.matches(line), |id| task.id == id)).map(|(id, _)| From::Running(id.clone()));
        let finished = live.finished_tasks.iter().enumerate().filter(|(_, task)| native_id.map_or_else(|| task.matches(line), |id| task.id == id)).map(|(at, _)| From::Finished(at));
        let mut found: Vec<From> = running.chain(finished).collect();
        // Antigravity can end a command before frag has seen its task. Then it is one of the turn.
        if native_id.is_none() || found.is_empty() {
            found.extend(live.commands.iter().enumerate().filter(|(_, command)| command.line == line).map(|(at, _)| From::Turn(at)));
        }
        // The same command runs in the background and in the turn: nobody can say which one ended.
        let unclear = found.len() > 1 && found.iter().any(|from| !matches!(from, From::Turn(_)));
        let now = live.turn.as_ref().map(|turn| (turn.id, turn.todo.job));
        // Then a failure stays open on the jobs of all of them.
        let suspects: Vec<(Option<JobId>, Option<&AllowedCommand>)> = found.iter().filter(|_| unclear && exit != 0).filter_map(|from| Some(match from {
            From::Running(id) => live.tasks.get(id).map(|task| (task.job.or(last_job), task.command.as_ref()))?,
            From::Finished(at) => live.finished_tasks.get(*at).map(|task| (task.job.or(last_job), task.command.as_ref()))?,
            From::Turn(at) => (now?.1.or(last_job), live.commands.get(*at)),
        })).collect();
        let suspects: BTreeMap<Option<JobId>, Option<PathBuf>> = suspects.into_iter().map(|(job, command)| (job, command.map(|command| command.cwd.clone()))).collect();
        let (mut task, mut command) = (None, None);
        match found.into_iter().next().filter(|_| !unclear) {
            Some(From::Running(id)) => task = live.tasks.get_mut(&id).map(|task| { task.saw_result = true; task.clone() }),
            Some(From::Finished(at)) => task = live.finished_tasks.remove(at),
            Some(From::Turn(at)) => command = Some(live.commands.remove(at)),
            None => {}
        }
        let (turn, job) = match &task {
            Some(task) => (task.origin, task.job.or(last_job)),
            None if unclear => (None, None),
            // Between turns it can only be of the last one.
            None => now.map_or((None, last_job), |(turn, job)| (Some(turn), job.or(last_job))),
        };
        let command = command.or_else(|| task.as_ref().and_then(|task| task.command.clone()));
        let cwd_of_crew = self.recorder.cwd().to_owned();
        let cwd = command.map_or_else(|| cwd_of_crew.clone(), |command| command.cwd);
        let mut payload = json!({"exit": exit, "cwd": cwd});
        if exit != 0 && report::sandbox_refused(tail) { payload["sandbox_refused"] = json!(true); }
        if let Some(task) = &task {
            payload["background_start"] = json!(task.event);
            if !tail.is_empty() { payload["background_output"] = json!(db::task_tail(tail)); }
        }
        let entry = Entry::new(Kind::Command, line).role(role).job(job).with(payload);
        self.event(match turn { Some(turn) => entry.parent(turn), None => entry })?;
        let project = self.recorder.project().to_owned();
        for (job, cwd) in suspects {
            let cwd = cwd.unwrap_or_else(|| cwd_of_crew.clone());
            if policy::classify(&policy::Request { kind: policy::Kind::Command(line), cwd: &cwd, project: &project, closed: &[] }) == policy::Class::Read { continue; }
            self.update_seen(role, job, |seen| {
                let text = format!("unclear which of several equal commands ended with exit {exit}: {line}");
                seen.background_failures.insert(unclear_name(line, &cwd), text);
            })?;
        }
        if !unclear {
            self.update_seen(role, job, |seen| {
                if let Some(task) = &task { seen.background_failures.remove(&task.id); }
                if exit == 0 { seen.background_failures.remove(&unclear_name(line, &cwd)); }
                seen.facts.ran(line, &cwd, &project, exit, tail);
            })?;
        }
        Ok(())
    }

    /// The job a failure of a role without a turn counts for. The Coordinator's own ones have none.
    fn last_job(&self, role: &str) -> Result<Option<JobId>> {
        if role == COORDINATOR { return Ok(None); }
        db::last_job(&self.store.conn, &self.session, role)
    }

    /// Leaves something of a role open for the user.
    pub(super) fn leave_open(&mut self, role: &str, job: Option<JobId>, key: &str, text: String) -> Result<()> {
        self.update_seen(role, job, |seen| { seen.background_failures.insert(key.to_owned(), text); })
    }

    /// Adds to what is known of a job, also after it has ended, or of the Coordinator. What another role does without
    /// a job counts for its last one.
    pub(super) fn update_seen(&mut self, role: &str, job: Option<JobId>, update: impl FnOnce(&mut db::Seen)) -> Result<()> {
        let job = match job { None => self.last_job(role)?, job => job };
        if let Some(job) = job {
            let mut known = db::job(&self.store.conn, &self.session, job)?;
            update(&mut known.seen);
            known.forget_solved();
            let seen = known.seen;
            db::set_seen(&self.store.conn, &self.session, job, &seen)?;
            if let Some(turn) = &mut self.live(role).turn && turn.todo.job == Some(job) { turn.seen = seen; }
            db::refresh_job_result(&self.store.conn, &self.session, job)?;
        } else if role == COORDINATOR {
            update(&mut self.runtime.coordinator);
            let seen = self.runtime.coordinator.clone();
            if let Some(turn) = &mut self.live(role).turn { turn.seen = seen; }
        }
        Ok(())
    }
}

/// A command that got a yes, with the paths it names.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct AllowedCommand {
    /// The request that got it.
    #[serde(skip)]
    request: String,
    line: String,
    note: Option<String>,
    cwd: PathBuf,
    paths: Vec<PathBuf>,
}

impl AllowedCommand {
    /// Whether a task with this title can be this command. The driver puts the subagent before the note.
    fn matches(&self, title: &str) -> bool {
        self.line == title || self.note.as_deref().is_some_and(|note| note == title
            || note.strip_prefix("Subagent ").and_then(|note| note.split_once(": ")).is_some_and(|(_, note)| note == title))
    }
}

/// A command in the background, known by its role and its native id. It belongs to the turn that started it.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct RunningTask {
    /// Its number in the log, and in the recorder once that turn has ended.
    #[serde(skip)]
    event: i64,
    id: String,
    title: String,
    origin: Option<i64>,
    job: Option<JobId>,
    command: Option<AllowedCommand>,
    #[serde(skip)]
    saw_result: bool,
    #[serde(skip)]
    tail: String,
}

impl RunningTask {
    fn matches(&self, line: &str) -> bool { self.command.as_ref().map_or(self.title == line, |command| command.line == line) }

    fn paths(&self) -> &[PathBuf] { self.command.as_ref().map_or(&[], |command| &command.paths) }
}

/// The only command of the turn that this title of a task names.
fn command_of(commands: &[AllowedCommand], title: &str) -> Option<usize> {
    unique(commands.iter().enumerate().filter(|(_, command)| command.matches(title)).map(|(at, _)| at))
}

/// The name of a failure that no job can be charged with, among the ids of background tasks.
fn unclear_name(line: &str, cwd: &Path) -> String { format!("unclear {} {line}", cwd.display()) }

/// Whether a message is more than the dots that Antigravity sends while it goes on.
fn says_something(text: &str) -> bool { !text.chars().all(|c| c.is_whitespace() || matches!(c, '.' | '…')) }

/// The only one, if there is just one.
fn unique<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}
