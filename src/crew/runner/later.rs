//! What the crew goes on with by itself once it rests: room in the sessions of all roles, what is due, and the user's goal.

use super::*;
use crate::crew::calls::GoalStatus;
use crate::crew::db::{Card, Command, Decision};
use crate::crew::flow::Input;
use crate::crew::later::{Goal, LATE, MAX_TIMERS, Timer};
use crate::crew::{amount, report};
use serde_json::json;

const MINUTE: i64 = 60_000;
/// How long a goal waits for background tasks of the Coordinator. After that it says itself what to do about them.
const TASKS_TAKE: i64 = 10 * MINUTE;
/// Rounds in which the Coordinator only wrote. More of them would not help.
const IDLE_ROUNDS: u32 = 2;

impl Runner {
    /// Only when the flow has nothing to start.
    pub(super) fn goes_further(&mut self) -> Result<bool> {
        if self.flow.running().is_some() { return Ok(false); }
        if let Some(role) = self.runtime.rooms.pop_front() {
            if let Err(error) = self.make_room(&role) {
                if is_lost(&error) { return Err(error); }
                self.event(Entry::new(Kind::Notice, &format!("{} makes no room: {error:#}", self.def.title(&role))).role(&role))?;
            }
            return Ok(true);
        }
        let now = (self.clock)();
        let due = self.runtime.timers.iter().position(|timer| timer.at <= now);
        if due.is_none() && !self.goal_goes_on() || !self.flow.waits().is_empty() { return Ok(false); }
        // The answer has to be the user's own.
        if db::asked(&self.store.conn, &self.session)? || !db::cards(&self.store.conn, &self.session)?.is_empty() { return Ok(false); }
        if let Some(at) = due { return self.send_due(at, now).map(|()| true); }
        self.goal_round(now)
    }

    /// Whether the crew works on after its last answer.
    pub(super) fn goal_goes_on(&self) -> bool { self.runtime.goal.as_ref().is_some_and(|goal| !goal.held) }

    /// Whether something comes at its time, for which the process has to stay.
    pub fn has_timers(&self) -> bool { self.halted.is_none() && !self.runtime.timers.is_empty() }

    // ---------- room ----------

    pub(super) fn make_room_everywhere(&mut self) -> Result<()> {
        ensure!(self.halted.is_none(), "the {} does not run; let it go on first", self.def.whole());
        let mut roles: Vec<String> = Vec::new();
        for role in self.def.roles.keys() {
            if self.has_worked(role)? { roles.push(role.clone()); }
        }
        ensure!(!roles.is_empty(), "nobody has worked yet, so there is nothing to make room in");
        self.runtime.rooms = roles.into();
        Ok(())
    }

    // ---------- timers ----------

    pub(super) fn add_timer(&mut self, mut timer: Timer) -> Result<()> {
        ensure!(self.halted != Some(State::Paused), "the {} is paused, so nothing would come; let it go on first", self.def.whole());
        ensure!(self.runtime.timers.len() < MAX_TIMERS, "a {} has at most {MAX_TIMERS} messages for later: /schedule shows them", self.def.whole());
        let when = if timer.at <= (self.clock)() { "now".into() } else { crate::model::local_time(timer.at) };
        let when = if timer.every.is_some() { format!("{}, first {when}", timer.rhythm()) } else { when };
        self.event(Entry::new(Kind::Notice, &format!("Comes {when}: {}", report::clip(&report::flat(&timer.text), 200))))?;
        while self.runtime.timers.iter().any(|other| other.made == timer.made) { timer.made += 1; }
        self.runtime.timers.push(timer);
        // Also a crew that was ended is there for it.
        if self.halted == Some(State::Done) { self.halted = None; }
        Ok(())
    }

    pub(super) fn drop_timer(&mut self, made: i64) -> Result<()> {
        let at = self.runtime.timers.iter().position(|timer| timer.made == made).context("it is not there any more")?;
        self.runtime.timers.remove(at);
        Ok(())
    }

    /// Does what is due, like a command of the user.
    fn send_due(&mut self, at: usize, now: i64) -> Result<()> {
        let timer = self.runtime.timers.remove(at);
        let short = report::clip(&report::flat(&timer.text), 200);
        if timer.expired(now) {
            return self.event(Entry::new(Kind::Notice, &format!("Not done, the loop expired after 7 days: {short}"))).map(drop);
        }
        let next = timer.next(now);
        let ends = next.is_none() && timer.every.is_some();
        // A loop only waits for its next round, but a time of day was meant.
        let missed = now - timer.at > LATE && !matches!(timer.every, Some(crate::crew::later::Every::Ms(_)));
        if let Some(next) = next { self.runtime.timers.insert(at, next); }
        if missed {
            let text = format!("Not done, because the {} did not run or was busy at {}: {short}", self.def.whole(), crate::model::local_time(timer.at));
            return self.event(Entry::new(Kind::Notice, &text)).map(drop);
        }
        if ends { self.event(Entry::new(Kind::Notice, &format!("Last run within the 7-day limit: {short}. /loop begins it again.")))?; }
        let rhythm = timer.rhythm();
        // In one with the timer, so that it comes once, also when frag is killed now.
        let done = self.whole(|this| match timer.command {
            // Like the others: it is done in the next step.
            Command::MakeRoom { role } => {
                let role = this.def.place(&role);
                ensure!(this.def.roles.contains_key(role), "{}", if this.def.solo { format!("{} is not here", this.def.title(role)) } else { format!("no role '{role}'") });
                this.runtime.rooms.push_back(role.to_owned());
                Ok(())
            }
            command => this.carry_out(command, Some(&rhythm)),
        })?;
        done.or_else(|error| self.not_done(&error))
    }

    // ---------- the goal ----------

    /// The user is there again.
    pub(super) fn renew_goal(&mut self) { if let Some(goal) = &mut self.runtime.goal { goal.renew(); } }

    pub(super) fn count_tokens(&mut self, role: &str, tokens: crate::crew::Tokens) -> Result<()> {
        if let Some(goal) = &mut self.runtime.goal { goal.tokens += tokens.new + tokens.out; }
        db::add_tokens(&self.store.conn, &self.session, role, tokens)
    }

    pub(super) fn set_goal(&mut self, text: Option<&str>) -> Result<()> {
        let Some(text) = text else {
            ensure!(self.runtime.goal.take().is_some(), "there is no goal");
            for (id, _, card) in db::cards(&self.store.conn, &self.session)? {
                if matches!(card, Card::Goal { .. }) { self.settle(id, None, "withdrawn")?; }
            }
            self.drop_round()?;
            return self.notice("The user dropped the goal.");
        };
        ensure!(!text.trim().is_empty(), "the goal is empty");
        self.message(&format!("/goal {}", text.trim()), json!({"images": []}))?;
        self.runtime.goal = Some(Goal::new(text.trim()));
        Ok(())
    }

    /// Takes back a round that has not begun, for example because it waits for the quota. One that also brings what the
    /// user wrote stays.
    fn drop_round(&mut self) -> Result<()> {
        let Some(todo) = self.runtime.todo.take_if(|todo| todo.info["round"].is_array() && todo.info["message"].as_str().is_none_or(|text| text.trim().is_empty()))
            else { return Ok(()) };
        self.flow.apply(Input::CoordinatorDone)?;
        for notice in todo.info["round"].as_array().into_iter().flatten().filter_map(|notice| notice.as_str()) { self.flow.apply(Input::Notice(notice.into()))?; }
        let agents: Vec<_> = self.limits.keys().filter(|(role, _)| role == COORDINATOR).map(|(_, agent)| *agent).collect();
        for agent in agents { self.withdraw_limit(COORDINATOR, agent)?; }
        Ok(())
    }

    /// It goes on with the user's next message.
    pub(super) fn hold_goal(&mut self, why: &str) -> Result<()> {
        let Some(goal) = self.runtime.goal.as_mut().filter(|goal| !goal.held) else { return Ok(()) };
        goal.held = true;
        self.event(Entry::new(Kind::Notice, &format!("The goal waits, because {why}. It goes on with your next message; /goal stop ends it."))).map(drop)
    }

    /// What the Coordinator said about the goal in its turn.
    pub(super) fn judged_goal(&mut self, status: GoalStatus, why: &str) -> Result<()> {
        let Some(goal) = self.runtime.goal.as_mut().filter(|goal| goal.known && !(goal.renewed && status == GoalStatus::Blocked)) else { return Ok(()) };
        let why = report::clip(&report::flat(why), 500);
        let text = match status {
            GoalStatus::Met => { self.runtime.goal = None; format!("The goal is met: {why}") }
            GoalStatus::Blocked => { goal.held = true; format!("The goal waits for you: {why}") }
        };
        self.event(Entry::new(Kind::Notice, &text)).map(drop)
    }

    /// The Coordinator ended a turn. One that fails would only fail again, and one that does nothing brings nothing.
    pub(super) fn goal_after(&mut self, failed: bool, acted: bool) -> Result<()> {
        let now = (self.clock)();
        let lead = self.def.lead();
        let Some(goal) = &mut self.runtime.goal else { return Ok(()) };
        goal.since = now;
        if goal.held || goal.renewed || !goal.known { return Ok(()); }
        goal.idle = if acted { 0 } else { goal.idle + 1 };
        let why = if failed { format!("{lead}'s turn failed") } else if goal.idle >= IDLE_ROUNDS { format!("{lead} did nothing more for it") } else { return Ok(()) };
        self.hold_goal(&why)
    }

    fn goal_round(&mut self, now: i64) -> Result<bool> {
        let tasks = self.roles.get(COORDINATOR).is_some_and(|live| !live.tasks.is_empty());
        let Some(goal) = &mut self.runtime.goal else { return Ok(false) };
        if tasks && now - goal.since < TASKS_TAKE { return Ok(false); }
        if goal.is_spent() { return self.ask_goal().map(|()| true); }
        let Some(turn) = self.flow.again() else { return Ok(false) };
        goal.rounds += 1;
        let notices = if let crate::crew::flow::Turn::Message(notices) = &turn { json!(notices) } else { json!([]) };
        let mut todo = self.lead_turn(turn)?;
        todo.info["round"] = notices;
        self.runtime.todo = Some(todo);
        Ok(true)
    }

    /// Three rounds of jobs are over. A goal goes on with them as long as it may. None: there is no goal.
    pub(super) fn goal_takes_rounds(&mut self) -> Result<Option<bool>> {
        let Some(goal) = self.runtime.goal.as_mut().filter(|goal| !goal.held) else { return Ok(None) };
        if db::cards(&self.store.conn, &self.session)?.iter().any(|(_, _, card)| matches!(card, Card::Goal { .. })) { return Ok(Some(false)); }
        if goal.is_spent() { return self.ask_goal().map(|()| Some(true)); }
        goal.rounds += 1;
        self.flow.apply(Input::MoreRounds(true))?;
        Ok(Some(true))
    }

    fn ask_goal(&mut self) -> Result<()> {
        let Some(goal) = &self.runtime.goal else { return Ok(()) };
        let (rounds, tokens) = (goal.rounds, goal.tokens);
        let text = format!("The goal is not met after {rounds} rounds and {} tokens. Go on?", amount(tokens));
        self.show(COORDINATOR, 0, &text, &Card::Goal { rounds, tokens }).map(drop)
    }

    pub(super) fn goal_answer(&mut self, card: i64, decision: &Decision) -> Result<()> {
        let yes = *decision == Decision::Allow;
        let open: Vec<JobId> = self.flow.open().map(|(id, _)| id).collect();
        if self.flow.asks() { self.flow.apply(Input::MoreRounds(yes))?; }
        for id in open {
            if self.flow.job(id).is_none() { self.drop_job(id)?; }
        }
        self.settle(card, Some(decision), if yes { "go on" } else { "stop" })?;
        if yes { self.renew_goal(); return Ok(()); }
        self.runtime.goal = None;
        self.notice("The user ended the goal. It was not met.")
    }

    /// All of it ends with Stop but the timers, which the user takes back one by one.
    pub(super) fn stop_further(&mut self) -> Result<()> {
        self.runtime.rooms.clear();
        if self.runtime.goal.take().is_some() { self.event(Entry::new(Kind::Notice, "The goal has ended."))?; }
        let left = self.runtime.timers.len();
        if left > 0 {
            let text = if left == 1 { "1 message still comes later".to_owned() } else { format!("{left} messages still come later") };
            self.event(Entry::new(Kind::Notice, &format!("{text}. /schedule shows and removes what comes.")))?;
        }
        Ok(())
    }
}
