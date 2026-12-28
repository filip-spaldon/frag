//! The tasks that wait behind the work of the crew, and where a message goes that comes in the middle of it.

use super::requests::aside;
use super::turns::Item;
use super::*;
use crate::crew::db::{Card, Queued};
use crate::crew::def::Access;
use crate::crew::driver::TurnInput;
use crate::crew::flow::{Action, Input};
use crate::crew::queue::{self, Arrived, Place, Task, Work};
use crate::crew::report;
use crate::noise;
use serde_json::{Value, json};

/// Characters of a text for the model that says where a message belongs.
const PART: usize = 4_000;

impl Runner {
    /// A message of the user. One that comes in the middle of the work goes to it only if it belongs there.
    pub(super) fn arrives(&mut self, text: &str, info: Value) -> Result<()> {
        let works = self.is_at_work()?;
        if self.halted.is_some() || !works && self.runtime.queue.arrived.is_empty() {
            self.renew_goal();
            return self.message(text, info);
        }
        let task = self.new_task(text, info)?;
        let (place, work) = if works { (Place::Unknown, Some(self.runtime.queue.work)) } else { (Place::Work, None) };
        if works { self.judge(&task)?; }
        self.runtime.queue.arrived.push_back(Arrived { task, place, work });
        Ok(())
    }

    fn new_task(&mut self, text: &str, info: Value) -> Result<Task> { self.runtime.queue.task(text, (self.clock)(), info) }

    /// Puts a task at the end of the queue, whatever the crew does.
    pub(super) fn comes_next(&mut self, text: &str, info: Value) -> Result<()> {
        self.waits_behind(text, info)?;
        // Also a crew that was ended is there for it.
        if self.halted == Some(State::Done) { self.halted = None; }
        Ok(())
    }

    pub(super) fn waits_behind(&mut self, text: &str, info: Value) -> Result<()> {
        let task = self.new_task(text, info)?;
        self.runtime.queue.add(task);
        Ok(())
    }

    /// Whether the crew goes on only with what the user says next.
    fn asks_user(&self) -> Result<bool> {
        let asks = |card: &Card| matches!(card, Card::Rounds | Card::Goal { .. } | Card::QuotaWarning { .. } | Card::Quota { until: None, .. });
        Ok(db::asked(&self.store.conn, &self.session)? || db::cards(&self.store.conn, &self.session)?.iter().any(|(_, _, card)| asks(card)))
    }

    /// Whether there is work a message can belong to. What the crew asks gets its answer from the next message, and one to a
    /// crew that is paused lets it go on.
    pub(super) fn is_at_work(&self) -> Result<bool> {
        if self.halted.is_some() || self.asks_user()? { return Ok(false); }
        let works = |live: &Live| live.turn.as_ref().is_some_and(|turn| turn.item != Some(Item::Own));
        Ok(self.roles.values().any(works) || self.runtime.todo.is_some() || self.flow.goes_on() || !self.flow.waits().is_empty() || self.goal_goes_on())
    }

    fn judge(&mut self, task: &Task) -> Result<()> {
        let part = |text: &str| report::clip(&self.scrubber.redact(text).0, PART);
        let now = match self.flow.running() {
            Some(Some(id)) => self.flow.job(id).map_or_else(String::new, |job| format!("{}: {}", job.role, if job.instruction.is_empty() { "checks the changes" } else { &job.instruction })),
            _ => format!("{} works on it itself", self.def.lead()),
        };
        // What the Coordinator gets next belongs to this work, and is all of it when nothing runs yet.
        let mut task_now: Vec<String> = db::waiting_messages(&self.store.conn, &self.session)?.into_iter().map(|event| event.text).collect();
        if task_now.is_empty() || self.flow.running().is_some() { task_now.insert(0, db::message(&self.store.conn, &self.session, None)?); }
        let work = Work { task: part(&task_now.join("\n\n")), now: part(&now),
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
        if queue.arrived[at].place == Place::Work && queue.arrived[at].work.is_none() && self.is_at_work()? {
            // It came to a crew at rest, and the one before it has given that one work.
            let task = queue.arrived[at].task.clone();
            let arrived = &mut self.runtime.queue.arrived[at];
            (arrived.place, arrived.work) = (Place::Unknown, Some(self.runtime.queue.work));
            return self.judge(&task).map(|()| true);
        }
        if queue.arrived[at].place == Place::Work {
            // One after another: the word of an agent that it has one does not name it.
            if at > 0 { return Ok(false); }
            return self.goes_to_work(at).map(|()| true);
        }
        let task = queue.arrived[at].task.clone();
        // frag was started again meanwhile.
        let Some(judging) = self.judging.iter().find(|judging| judging.id == task.id) else { return self.judge(&task).map(|()| true) };
        let belongs = match judging.belongs() {
            // The work is over and nothing else waits, so there is nothing to choose from. What the crew asked meanwhile is
            // answered only by what belongs to it.
            None if queue.tasks.is_empty() && !self.is_at_work()? && !self.asks_user()? => None,
            None => return Ok(false),
            Some(said) => said.ok(),
        };
        match belongs {
            Some(true) => self.runtime.queue.arrived[at].place = Place::Work,
            Some(false) => {
                self.runtime.queue.arrived.remove(at);
                self.runtime.queue.add(task);
            }
            // Not before one that an agent has not taken yet: the Coordinator may get that one too.
            None if at > 0 => return Ok(false),
            None => self.goes_to_coordinator(at)?,
        }
        Ok(true)
    }

    /// The Coordinator gets it with its next turn, which comes before everything else.
    fn goes_to_coordinator(&mut self, at: usize) -> Result<()> {
        let Some(Arrived { task, .. }) = self.runtime.queue.arrived.remove(at) else { return Ok(()) };
        self.renew_goal();
        self.message(&task.text, task.info)
    }

    /// Gives it to the agent that works, if that one can take it now.
    fn goes_to_work(&mut self, at: usize) -> Result<()> {
        // The crew works on something else by now.
        let same = self.runtime.queue.arrived[at].work == Some(self.runtime.queue.work);
        // It may correct one that the Coordinator gets only with its next turn.
        let first = db::waiting_messages(&self.store.conn, &self.session)?.is_empty();
        let Some(role) = self.takes_more().filter(|_| same && first) else { return self.goes_to_coordinator(at) };
        self.renew_goal();
        let task = &self.runtime.queue.arrived[at].task;
        let mut note = String::from(if role != COORDINATOR && self.def.solo {
            "The user writes this while you do your job. Do what of it is part of your job, and name the rest in your report. The agent you help gets it too."
        } else if role == COORDINATOR {
            "The user writes this while you work. It belongs to this work: take it into account in this turn."
        } else {
            "The user writes this while you do your job. Do what of it is part of your job, and name the rest in your report. The Coordinator gets it too."
        });
        if let Some(named) = self.named(self.agent(&role), &task.text) { note = format!("{note}\n{named}"); }
        if let Some(images) = attached(&task.info) { note = format!("{note}\n{images}"); }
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
        task.info["turn"] = json!(self.live(role).turn.as_ref().map(|turn| turn.id));
        let images = db::paths_in(&task.info);
        let given = attached(&task.info).map_or_else(|| task.text.clone(), |images| format!("{}\n\n{}", task.text, noise::crew_note(&images)));
        self.event(Entry::new(Kind::User, &task.text).with(task.info))?;
        if let Some(turn) = &mut self.live(role).turn {
            // Whoever goes on with this turn has to know it too. The open items stay at the end.
            let bare = turn.todo.info["bare"].as_u64().map(|bare| bare as usize);
            if let Some(bare) = db::insert(&mut turn.todo.text, bare, &given) { turn.todo.info["bare"] = json!(bare); }
            turn.todo.images.extend(images.iter().cloned());
            if let Some(message) = turn.todo.info["message"].as_str() { turn.todo.info["message"] = json!(format!("{message}\n\n{}", task.text)); }
            let (turn, job) = (turn.id, turn.todo.job);
            db::add_message(&self.store.conn, &self.session, turn, job, &given, &task.text, &images)?;
        }
        if role != COORDINATOR {
            self.flow.apply(Input::Notice(format!("The user wrote this while {0} worked, and {0} has got it: {1}", self.def.called(role), task.text)))?;
        }
        self.store.touch_session(&self.session)
    }

    /// Before Stop: what an agent has read already does not wait any more.
    pub(super) fn hear_added(&mut self) -> Result<()> {
        for role in self.roles.keys().cloned().collect::<Vec<_>>() {
            let live = self.live(&role);
            live.read_all();
            let (added, others) = std::mem::take(&mut live.events).into_iter().partition(|event| matches!(event, DriverEvent::Added(_)));
            live.events = others;
            let added: VecDeque<DriverEvent> = added;
            for event in added {
                if matches!(event, DriverEvent::Added(true)) { self.added(&role, true)?; } else { self.not_added(&role); }
            }
        }
        Ok(())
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
                queue.arrived.push_back(Arrived { task, place: Place::Work, work: Some(queue.work) });
            }
            Queued::Drop(id) => { queue.take(id)?; }
            Queued::Shift { id, up } => queue.shift(id, up)?,
            Queued::Go => {
                ensure!(!queue.tasks.is_empty(), "nothing waits");
                ensure!(self.halted != Some(State::Paused), "the {} is paused; let it go on first", self.def.whole());
                queue.held = None;
            }
        }
        if self.halted == Some(State::Done) && !matches!(change, Queued::Drop(_) | Queued::Shift { .. }) { self.halted = None; }
        Ok(())
    }

    /// Whether the queue goes on, when the flow has nothing to start: no job of the work before is open.
    pub(super) fn next_is_due(&self) -> Result<bool> {
        let queue = &self.runtime.queue;
        Ok(queue.held.is_none() && queue.arrived.is_empty() && !queue.tasks.is_empty() && self.runtime.goal.is_none() && self.flow.open().next().is_none()
            && !db::asked(&self.store.conn, &self.session)? && db::cards(&self.store.conn, &self.session)?.is_empty())
    }

    /// What the crew does for its queue when the flow has nothing to start: what is left of the work before, then the next task.
    /// That one leaves the queue only with its turn, so Stop finds it here or there.
    pub(super) fn next_of_queue(&mut self) -> Result<Action> {
        if self.flow.running().is_some() || !self.runtime.rooms.is_empty() || !self.next_is_due()? { return Ok(Action::Idle); }
        // The Coordinator has not heard what it was given before. Together with the next task it would be one work.
        if self.runtime.unheard.is_some() { return Ok(self.flow.again().map_or(Action::Idle, Action::Coordinator)); }
        // A message in between holds the checks, and the Coordinator did not let them go on.
        if self.flow.holds() {
            self.flow.apply(Input::Continue)?;
        } else if let Some(task) = self.runtime.queue.first() {
            self.message(&task.text, task.info)?;
        }
        Ok(self.flow.next())
    }
}

/// Which images come with a message, for the agent.
fn attached(info: &Value) -> Option<String> {
    let numbers: Vec<String> = db::numbers_in(info).into_iter().map(crate::crew::images::mark).collect();
    (!numbers.is_empty()).then(|| format!("The attached images are, in this order: {}.", numbers.join(", ")))
}
