//! What the agents do: into the crew's log, the facts of the turn and the recorder.

use super::turns::{End, Item, task_name};
use super::*;
use crate::crew::flow::Input;
use crate::crew::record::paths::paths_in_command;
use crate::crew::report::{Refusal, RefusedBy};
use crate::noise;
use serde_json::json;

/// Bytes of a message that comes in parts.
const PARTS: usize = 100_000;
/// How often an agent whose turn ended because of a refusal is told to go on.
const REFUSALS: u32 = 8;

impl Runner {
    pub(super) fn listen(&mut self) -> Result<bool> {
        let mut moved = false;
        for role in self.roles.keys().cloned().collect::<Vec<_>>() {
            for _ in 0..EVENTS {
                let live = self.live(&role);
                let Some(event) = live.events.pop_front().or_else(|| live.read()) else { break };
                self.heard(&role, event)?;
                moved = true;
            }
        }
        Ok(moved)
    }

    fn heard(&mut self, role: &str, event: DriverEvent) -> Result<()> {
        if matches!(event, DriverEvent::TurnStarted | DriverEvent::Request { .. }) && self.live(role).turn.is_none() { self.woke(role)?; }
        let log = |this: &Self, kind, text: &str, payload| {
            let turn = this.roles.get(role).and_then(|live| live.turn.as_ref());
            let new = Entry::new(kind, text).role(role).job(turn.and_then(|turn| turn.todo.job)).with(payload);
            this.event(match turn { Some(turn) => new.parent(turn.id), None => new }).map(drop)
        };
        match event {
            DriverEvent::BackgroundChanged => return self.look_at_tasks(role),
            DriverEvent::SubagentStarted { native_id, name } => {
                db::hide_native(&self.store.conn, &self.session, role, self.agent(role), &native_id)?;
                log(self, Kind::Subagent, &name, json!({"native_id": native_id}))?;
            }
            DriverEvent::ProtocolError(error) => {
                log(self, Kind::Error, &error, json!({}))?;
                if let Some(turn) = &mut self.live(role).turn { turn.failure = error; }
            }
            DriverEvent::ToolStart { id, name, summary } => {
                log(self, Kind::Tool, &summary, json!({"id": id, "name": name}))?;
                if let Some(turn) = &mut self.live(role).turn {
                    if name.starts_with("mcp__frag-crew__") { turn.crew_calls.insert(id.clone()); }
                    turn.tools.insert(id);
                }
            }
            DriverEvent::ToolEnd { id, ok, summary } => {
                log(self, Kind::ToolEnd, &summary, json!({"id": id, "ok": ok}))?;
                if let Some(turn) = &mut self.live(role).turn {
                    turn.crew_calls.remove(&id);
                    turn.tools.remove(&id);
                }
            }
            DriverEvent::CommandEnd { line, exit, tail } => {
                log(self, Kind::Command, &line, json!({"exit": exit}))?;
                let (cwd, project) = (self.recorder.cwd().to_owned(), self.recorder.project().to_owned());
                if let Some(turn) = &mut self.live(role).turn { turn.seen.facts.ran(&line, &cwd, &project, exit, &tail); }
                self.keep_facts(role)?;
                let paths = paths_in_command(&line, &cwd, &self.paths.home);
                if !paths.is_empty() { self.done(role, |recorder, turn| recorder.after(turn, &paths))?; }
            }
            DriverEvent::FileChange { path, content } => {
                log(self, Kind::File, &path, json!({}))?;
                match content {
                    Some(content) => self.done(role, |recorder, turn| recorder.wrote(turn, Path::new(&path), content.as_bytes()))?,
                    None => self.done(role, |recorder, turn| recorder.after(turn, &[path.into()]))?,
                }
            }
            DriverEvent::Message(text) => {
                let Some(turn) = &mut self.live(role).turn else { return Ok(()) };
                turn.parts.clear();
                // Only the last message counts as the answer, and it is not known before the end.
                let earlier = std::mem::replace(&mut turn.text, text.clone());
                if !earlier.is_empty() && earlier != text { log(self, Kind::Said, &earlier, json!({}))?; }
            }
            DriverEvent::TextDelta(text) => {
                if let Some(turn) = &mut self.live(role).turn && turn.parts.len() + text.len() <= PARTS { turn.parts.push_str(&text); }
            }
            DriverEvent::Refused { what, reason } => {
                let Some(turn) = &mut self.live(role).turn else { return Ok(()) };
                if let Some(at) = turn.told.iter().position(|told| *told == reason) {
                    turn.told.remove(at);
                } else {
                    self.refused(role, &what, RefusedBy::Agent(reason))?;
                }
            }
            DriverEvent::Usage { new, cached, out } => {
                let tokens = super::super::Tokens { new, cached, out };
                match &mut self.live(role).turn {
                    Some(turn) => turn.tokens += tokens,
                    None => db::add_tokens(&self.store.conn, &self.session, role, tokens)?,
                }
            }
            DriverEvent::RateLimited { resets_at } => {
                if let Some(turn) = &mut self.live(role).turn { turn.limit = Some(resets_at); }
            }
            DriverEvent::Request { id, request, escalated } => self.request(role, id, request, escalated)?,
            DriverEvent::PermissionCancelled { id } => {
                if let Some(turn) = &mut self.live(role).turn && let Some(open) = turn.requests.remove(&id) { self.withdraw(&open)?; }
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
                    self.event(Entry::new(Kind::Notice, &text))?;
                }
            }
            DriverEvent::Ready { .. } | DriverEvent::TurnStarted | DriverEvent::Thinking(_) => {}
        }
        if let Some(turn) = &mut self.live(role).turn { turn.silent = 0; }
        Ok(())
    }

    /// An agent works without being asked, for example because a task in the background ended.
    fn woke(&mut self, role: &str) -> Result<()> {
        let job = self.flow.waits().into_iter().map(|(id, _)| id).find(|id| self.flow.job(*id).is_some_and(|job| job.role == role));
        let item = match job {
            _ if role != COORDINATOR && job.is_none() || self.live(role).restart => Item::Own,
            job if self.todo.is_none() && self.flow.apply(Input::Woke(job)).is_ok() => job.map_or(Item::Lead, Item::Job),
            _ => Item::Own,
        };
        let todo = Todo { job, ..Todo::default() };
        let id = self.atomic(|this| {
            this.save_flow()?;
            this.event(Entry::new(Kind::Turn, "").role(role).job(job).with(json!({"own": item == Item::Own})))
        })?;
        let seen = self.seen(item)?;
        self.live(role).turn = Some(Turn::new(id, item, todo, seen));
        if let Err(error) = self.open_turn(role, id) {
            self.close(role)?;
            self.end_turn(role, End::Broken(format!("{error:#}")))?;
        }
        Ok(())
    }

    fn turn_done(&mut self, role: &str, text: String, refused: bool) -> Result<()> {
        let stopped = self.flow.stopped();
        let Some(turn) = &mut self.live(role).turn else { return Ok(()) };
        if !text.trim().is_empty() { turn.text = text; }
        // Antigravity ends at a refusal; the reason goes with its next message.
        if refused && turn.item != Some(Item::Own) && turn.refusals < REFUSALS && !stopped {
            turn.refusals += 1;
            let id = turn.id;
            let text = noise::crew_note("Go on without what was refused. If that is not possible, end and say what you could not do.");
            match self.send_more(role, id, text) {
                Ok(()) => return Ok(()),
                Err(error) => if let Some(turn) = &mut self.live(role).turn { turn.failure = format!("{error:#}"); },
            }
        }
        self.end_turn(role, End::Done)
    }

    pub(super) fn refused(&mut self, role: &str, what: &str, by: RefusedBy) -> Result<()> {
        let id = self.roles.get(role).and_then(|live| live.turn.as_ref()).map(|turn| (turn.id, turn.todo.job));
        let Some((id, job)) = id else { return Ok(()) };
        self.event(Entry::new(Kind::Refused, what).role(role).job(job).parent(id).with(json!({"by": by})))?;
        if let Some(turn) = &mut self.live(role).turn { turn.seen.facts.refused.push(Refusal { what: what.into(), by, solved: false }); }
        self.keep_facts(role)
    }

    /// Saves what is known of a job, so that it outlives frag.
    pub(super) fn keep_facts(&self, role: &str) -> Result<()> {
        match self.roles.get(role).and_then(|live| live.turn.as_ref()) {
            Some(Turn { item: Some(Item::Job(id)), seen, .. }) => db::set_seen(&self.store.conn, &self.session, *id, seen),
            _ => Ok(()),
        }
    }

    /// Tells the recorder that an action has ended.
    fn done(&mut self, role: &str, tell: impl FnOnce(&mut Recorder, JobId) -> Result<()> + Send) -> Result<()> {
        let Some(turn) = &self.live(role).turn else { return Ok(()) };
        let id = turn.id;
        if let Err(error) = self.record(|recorder| tell(recorder, id)) {
            self.event(Entry::new(Kind::Error, &format!("frag could not record a change: {error:#}")).role(role).parent(id))?;
        }
        Ok(())
    }

    fn look_at_tasks(&mut self, role: &str) -> Result<()> {
        let live = self.live(role);
        let Some(process) = &mut live.process else { return Ok(()) };
        let now = match process.driver.background() {
            Ok(now) => now,
            Err(error) => {
                self.event(Entry::new(Kind::Error, &format!("no list of the background tasks: {error:#}")).role(role))?;
                return Ok(());
            }
        };
        let running = now.iter().filter(|task| task.running).cloned().collect();
        let known = std::mem::replace(&mut live.tasks, running);
        for old in known {
            match now.iter().find(|task| task.id == old.id) {
                Some(task) if task.running => {}
                Some(task) => self.task_ended(role, task)?,
                None => self.task_ended(role, &old)?,
            }
        }
        Ok(())
    }

    pub(super) fn task_ended(&mut self, role: &str, task: &BackgroundTask) -> Result<()> {
        let name = task_name(role, &task.id);
        let awaited = self.flow.waits().iter().any(|(_, waits)| *waits == name);
        self.flow.apply(Input::TaskEnded { task: name })?;
        if let Some(turn) = &mut self.live(role).turn { turn.ended_tasks.insert(task.id.clone()); }
        if awaited { return self.save_flow(); }
        let how = match task.ok { Some(true) => " with success", Some(false) => " with a failure", None => "" };
        self.notice(&format!("The background task '{}' of {role} has ended{how}.", task.title))
    }
}
