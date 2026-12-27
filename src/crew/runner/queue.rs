//! The tasks that wait behind the work of the crew, and where a message goes that comes in the middle of it.

use super::requests::aside;
use super::turns::Item;
use super::*;
use crate::crew::db::{Card, Queued};
use crate::crew::def::Access;
use crate::crew::driver::TurnInput;
use crate::crew::flow::Input;
use crate::crew::queue::{self, Arrived, Place, Task, Work};
use crate::crew::report;
use crate::noise;
use serde_json::{Value, json};

/// Characters of a text for the model that says where a message belongs.
const PART: usize = 4_000;

impl Runner {
    /// A message of the user. One that comes in the middle of the work goes to it only if it belongs there.
    pub(super) fn arrives(&mut self, text: &str, info: Value) -> Result<()> {
        if !self.is_at_work()? { return self.message(text, info); }
        let task = self.new_task(text, info)?;
        self.judge(&task)?;
        self.runtime.queue.arrived.push_back(Arrived { task, place: Place::Unknown });
        Ok(())
    }

    fn new_task(&mut self, text: &str, info: Value) -> Result<Task> { self.runtime.queue.task(text, (self.clock)(), info) }

    /// Puts a task at the end of the queue, whatever the crew does.
    pub(super) fn comes_next(&mut self, text: &str, info: Value) -> Result<()> {
        let task = self.new_task(text, info)?;
        self.runtime.queue.tasks.push_back(task);
        // Also a crew that was ended is there for it.
        if self.halted == Some(State::Done) { self.halted = None; }
        Ok(())
    }

    /// Whether there is work a message can belong to. What the crew asks gets its answer from the next message, and one to a
    /// crew that is paused lets it go on.
    fn is_at_work(&self) -> Result<bool> {
        if self.halted.is_some() || db::asked(&self.store.conn, &self.session)? { return Ok(false); }
        let asks = |card: &Card| matches!(card, Card::Rounds | Card::Goal { .. } | Card::QuotaWarning { .. } | Card::Quota { until: None, .. });
        if db::cards(&self.store.conn, &self.session)?.iter().any(|(_, _, card)| asks(card)) { return Ok(false); }
        let works = |live: &Live| live.turn.as_ref().is_some_and(|turn| turn.item != Some(Item::Own));
        Ok(self.roles.values().any(works) || self.runtime.todo.is_some() || self.flow.goes_on() || !self.flow.waits().is_empty() || self.goal_goes_on())
    }

    fn judge(&mut self, task: &Task) -> Result<()> {
        let part = |text: &str| report::clip(&self.scrubber.redact(text).0, PART);
        let now = match self.flow.running() {
            Some(Some(id)) => self.flow.job(id).map_or_else(String::new, |job| format!("{}: {}", job.role, if job.instruction.is_empty() { "checks the changes" } else { &job.instruction })),
            _ => "the Coordinator works on it itself".into(),
        };
        let work = Work { task: part(&db::message(&self.store.conn, &self.session, None)?), now: part(&now),
            waiting: self.runtime.queue.tasks.iter().map(|task| report::clip(&part(&task.text), 300)).collect() };
        let (judging, think) = queue::judge(&self.explain, task.id, &work, &part(&task.text));
        self.judging.push(judging);
        self.after_commit(|_| { aside(think); Ok(()) })
    }

    /// Brings the first message that has no place yet to its place. The later ones wait: they can refer to it.
    pub(super) fn sort_arrived(&mut self) -> Result<bool> {
        let queue = &self.runtime.queue;
        self.judging.retain(|judging| queue.arrived.iter().any(|arrived| arrived.task.id == judging.id));
        if self.halted.is_some() { return Ok(false); }
        let Some(at) = queue.arrived.iter().position(|arrived| !matches!(arrived.place, Place::Given(_))) else { return Ok(false) };
        if queue.arrived[at].place == Place::Work { return self.goes_to_work(at).map(|()| true); }
        let task = queue.arrived[at].task.clone();
        // frag was started again meanwhile.
        let Some(judging) = self.judging.iter().find(|judging| judging.id == task.id) else { return self.judge(&task).map(|()| true) };
        let belongs = match judging.belongs() {
            // The work is over and nothing else waits, so there is nothing to choose from.
            None if queue.tasks.is_empty() && !self.is_at_work()? => None,
            None => return Ok(false),
            Some(said) => said.ok(),
        };
        match belongs {
            Some(true) => self.goes_to_work(at)?,
            Some(false) => {
                self.runtime.queue.arrived.remove(at);
                self.runtime.queue.tasks.push_back(task);
            }
            None => self.goes_to_coordinator(at)?,
        }
        Ok(true)
    }

    /// The Coordinator gets it with its next turn, which comes before everything else.
    fn goes_to_coordinator(&mut self, at: usize) -> Result<()> {
        let Some(Arrived { task, .. }) = self.runtime.queue.arrived.remove(at) else { return Ok(()) };
        self.message(&task.text, task.info)
    }

    /// Gives it to the agent that works, if that one can take it now.
    fn goes_to_work(&mut self, at: usize) -> Result<()> {
        let Some(role) = self.takes_more() else { return self.goes_to_coordinator(at) };
        let task = &self.runtime.queue.arrived[at].task;
        let mut note = String::from(if role == COORDINATOR {
            "The user writes this while you work. It belongs to this work: take it into account in this turn."
        } else {
            "The user writes this while you do your job. Do what of it is part of your job, and name the rest in your report. The Coordinator gets it too."
        });
        if let Some(named) = self.named(self.agent(&role), &task.text) { note = format!("{note}\n{named}"); }
        let numbers: Vec<String> = db::numbers_in(&task.info).into_iter().map(crate::crew::images::mark).collect();
        if !numbers.is_empty() { note = format!("{note}\nThe attached images are, in this order: {}.", numbers.join(", ")); }
        let more = TurnInput { text: format!("{}\n\n{}", noise::crew_note(&note), task.text), images: db::paths_in(&task.info), writable: Vec::new() };
        let id = task.id;
        self.runtime.queue.arrived[at].place = Place::Given(role.clone());
        self.after_commit(move |this| {
            let given = this.live(&role).process.as_mut().map_or(Ok(false), |process| process.driver.add(&more));
            if matches!(given, Ok(true)) { return Ok(()); }
            this.atomic(|this| match this.runtime.queue.arrived.iter().position(|arrived| arrived.task.id == id) {
                Some(at) => this.goes_to_coordinator(at),
                None => Ok(()),
            })
        })
    }

    /// The role whose turn can go on with one more text. One that only reads or checks could not do what it asks for.
    fn takes_more(&self) -> Option<String> {
        if self.flow.stopped() { return None; }
        self.roles.iter().find(|(name, live)| live.process.is_some() && live.turn.as_ref().is_some_and(|turn| !turn.cut && turn.limit.is_none() && match turn.item {
            Some(Item::Lead) => turn.todo.info.get("command").is_none(),
            Some(Item::Job(id)) => self.def.roles[*name].access == Access::Write && self.flow.job(id).is_some_and(|job| !job.instruction.is_empty()),
            _ => false,
        })).map(|(name, _)| name.clone())
    }

    /// The agent has read what it was given, or its turn ended before.
    pub(super) fn added(&mut self, role: &str, has: bool) -> Result<()> {
        let Some(at) = self.runtime.queue.arrived.iter().position(|arrived| matches!(&arrived.place, Place::Given(given) if given == role)) else { return Ok(()) };
        if !has {
            // A crew that is paused stays so: it is sorted once that goes on.
            if self.halted.is_none() { return self.goes_to_coordinator(at); }
            self.runtime.queue.arrived[at].place = Place::Work;
            return Ok(());
        }
        let Some(Arrived { mut task, .. }) = self.runtime.queue.arrived.remove(at) else { return Ok(()) };
        task.info["added"] = json!(role);
        self.event(Entry::new(Kind::User, &task.text).with(task.info))?;
        if let Some(turn) = &mut self.live(role).turn {
            // Whoever goes on with this turn has to know it too.
            turn.todo.text = format!("{}\n\n{}", turn.todo.text, task.text);
            if let Some(message) = turn.todo.info["message"].as_str() { turn.todo.info["message"] = json!(format!("{message}\n\n{}", task.text)); }
            let (turn, job) = (turn.id, turn.todo.job);
            db::add_message(&self.store.conn, &self.session, turn, job, &task.text)?;
        }
        if role != COORDINATOR {
            self.flow.apply(Input::Notice(format!("The user wrote this while {role} worked, and {role} has got it: {}", task.text)))?;
        }
        self.store.touch_session(&self.session)
    }

    /// The turn of a role is over. What it was given and did not read has no place yet.
    pub(super) fn not_added(&mut self, role: &str) {
        for arrived in &mut self.runtime.queue.arrived {
            if matches!(&arrived.place, Place::Given(given) if given == role) { arrived.place = Place::Work; }
        }
    }

    pub(super) fn change_queue(&mut self, change: Queued) -> Result<()> {
        let queue = &mut self.runtime.queue;
        match change {
            Queued::Add(id) => {
                let task = queue.take(id)?;
                queue.arrived.push_back(Arrived { task, place: Place::Work });
            }
            Queued::Drop(id) => { queue.take(id)?; }
            Queued::Shift { id, up } => queue.shift(id, up)?,
            Queued::Go => {
                ensure!(!queue.tasks.is_empty(), "nothing waits");
                ensure!(self.halted != Some(State::Paused), "the crew is paused; let it go on first");
                queue.held = None;
            }
        }
        if self.halted == Some(State::Done) && !matches!(change, Queued::Drop(_) | Queued::Shift { .. }) { self.halted = None; }
        Ok(())
    }

    /// Whether the next task begins now, when the flow has nothing to start: all of the work before is done.
    pub(super) fn next_is_due(&self) -> Result<bool> {
        let queue = &self.runtime.queue;
        Ok(queue.held.is_none() && queue.arrived.is_empty() && !queue.tasks.is_empty() && self.runtime.goal.is_none() && self.flow.open().next().is_none()
            && !db::asked(&self.store.conn, &self.session)? && db::cards(&self.store.conn, &self.session)?.is_empty())
    }

    pub(super) fn begin_next(&mut self) -> Result<()> {
        let Some(task) = self.runtime.queue.first() else { return Ok(()) };
        self.message(&task.text, task.info)
    }
}
