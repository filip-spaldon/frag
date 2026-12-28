//! The turns of the roles: what they are given, their start and their end.

use super::*;
use super::events::STOP_LIMIT;
use crate::crew::calls::{self, Call, Caller};
use crate::crew::db::{Card, Event, JobState, Seen};
use crate::crew::def::{Access, Mode};
use crate::crew::driver::{PlanStep, TurnInput};
use crate::crew::flow::{self, Action, Input};
use crate::crew::{commands as skills, images, mentions};
use crate::crew::prompts;
use crate::crew::queue::Held;
use crate::crew::record::{ChangedFile, RefMove};
use crate::crew::report::{self, Report};
use crate::crew::transcript;
use crate::noise;
use anyhow::Context;
use requests::{Left, Open};
use serde_json::{Value, json};
use std::fmt::Write;
use std::time::Instant;

/// Characters of one job's result for the Coordinator.
const RESULT: usize = 4_000;
/// Characters of a waiting job in the Coordinator's message.
const WAITING: usize = 300;

/// Tokens in a role's session from which it is not worth sending all of it again, and the rest after which an agent
/// has to: by then it no longer has what it read before.
const LARGE: u64 = 100_000;
const COLD_MINUTES: i64 = 30;

/// What a turn is given. It is kept until the turn has ended, for the case that it has to go on later.
#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Todo {
    pub job: Option<JobId>,
    pub text: String,
    pub images: Vec<PathBuf>,
    /// `takes`: the last message of the user it answers. `message`: the text of those messages. `results`: the jobs
    /// it is about. `command`: a slash command instead of a text. `room`: only the session is to be summed up.
    /// `bare`: the length of the text without the open items at its end. `split`: the message is a part of an earlier one.
    /// `later`: what a turn before this one put into the queue already.
    pub info: Value,
    /// Why it goes on.
    pub why: Option<String>,
}

impl Todo {
    pub fn again(event: &Event) -> Self {
        // Recovery supplies the reason through End::Later. An unsent turn has none.
        Self { job: event.job, text: event.text.clone(), images: db::images(event), info: event.payload.clone(), why: None }
    }

    pub fn command(name: &str, args: &str, typed: &str, user_id: i64) -> Self {
        Self {
            text: typed.into(),
            info: json!({"command": {"name": name, "args": args}, "takes": user_id, "message": typed}),
            ..Self::default()
        }
    }

    /// Belongs to no message and gives no answer.
    pub fn room() -> Self { Self { info: json!({"room": true, "own": true}), ..Self::default() } }

    pub(super) fn is_room(&self) -> bool { self.info["room"] == true }

    /// The same turn, which gives first what an earlier one was to give.
    fn after(mut self, mut earlier: Self) -> Self {
        if let Some(bare) = earlier.info["bare"].as_u64() { earlier.text.truncate(bare as usize); }
        self.text = format!("{}\n\n{}", earlier.text, self.text);
        earlier.images.append(&mut self.images);
        self.images = earlier.images;
        let message = |todo: &Value| todo["message"].as_str().unwrap_or_default().to_owned();
        let (before, now) = (message(&earlier.info), message(&self.info));
        // A turn for results names the last message again.
        if !before.trim().is_empty() && before != now {
            self.info["message"] = json!(if now.trim().is_empty() { before } else { format!("{before}\n\n{now}") });
        }
        if self.info["takes"].is_null() && self.info["results"].is_null() { self.info["takes"] = earlier.info["takes"].take(); }
        if earlier.info["split"] == true { self.info["split"] = json!(true); }
        if earlier.info["later"].is_array() { self.info["later"] = earlier.info["later"].take(); }
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Item {
    Lead,
    Job(JobId),
    /// The agent began it itself while something else ran. It has no tools of the crew.
    Own,
}

#[derive(Default)]
pub(super) struct Turn {
    /// The number of its event, and its name in the recorder and for the tools.
    pub id: i64,
    pub item: Option<Item>,
    pub todo: Todo,
    /// The last message, and the parts of one that did not come as a whole.
    pub text: String,
    pub parts: String,
    /// Its event, when the log has that message already.
    pub said: Option<i64>,
    /// What it thinks, until its next step.
    pub thought: String,
    /// Why the agent could not finish.
    pub failure: String,
    /// Everything through this event belonged to Claude's preceding task notification.
    pub task_through: i64,
    pub requests: BTreeMap<String, Open>,
    /// The requests its agent decides itself, until the call runs or comes back.
    pub left: BTreeMap<String, Left>,
    /// What was refused or taken back, so that it never ran.
    pub not_run: BTreeSet<String>,
    /// The reasons of frag's own refusals, which the agent's process reports again.
    pub told: Vec<String>,
    pub tools: BTreeSet<String>,
    /// Those of `tools` that are frag's own for the crew.
    pub crew_calls: BTreeSet<String>,
    /// All it has called itself, without its subagents.
    pub own_tools: BTreeSet<String>,
    /// An interrupt or an error ended it.
    pub cut: bool,
    /// Background tasks that ended meanwhile, by their native ids.
    pub ended_tasks: BTreeSet<String>,
    /// The paths its edits and commands name, and those of background tasks of other turns that ran meanwhile.
    pub named: BTreeSet<PathBuf>,
    pub of_others: BTreeSet<PathBuf>,
    pub seen: Seen,
    pub tokens: super::super::Tokens,
    /// The quota is used up, until then if the agent says so.
    pub limit: Option<Option<i64>>,
    /// How often the agent ended because of a refusal.
    pub refusals: u32,
    /// Milliseconds without a sign of life.
    pub silent: i64,
    /// The steps its agent planned last.
    pub plan: Vec<PlanStep>,
    /// Its agent has summed up its session.
    pub made_room: bool,
}

impl Turn {
    pub fn new(id: i64, item: Item, todo: Todo, seen: Seen) -> Self { Self { id, item: Some(item), todo, seen, ..Self::default() } }

    pub fn last_words(&self) -> String { if self.text.is_empty() { self.parts.clone() } else { self.text.clone() } }

    /// What it said last is no longer the last word of the turn. Empty when the log has it already.
    pub fn take_words(&mut self) -> String {
        let (text, parts) = (std::mem::take(&mut self.text), std::mem::take(&mut self.parts));
        if self.said.take().is_some() { String::new() } else if text.is_empty() { parts } else { text }
    }
}

pub(super) enum End {
    Done,
    Interrupted,
    /// The agent failed.
    Broken(String),
    /// frag ended it, and it goes on later.
    Later(String),
    /// The agent never got its text, because it had begun a turn by itself. It goes back to the queue as it was.
    Unsent,
}

/// The files a turn changed, and the refs it moved.
type Changes = (Vec<ChangedFile>, Vec<RefMove>);

/// A task of a role in the flow. Two agents can give the same name.
pub(super) fn task_name(role: &str, id: &str) -> String { format!("{role}:{id}") }

/// What a job of a role without quota waits for; no role's name has a space.
pub(super) fn quota_name(job: JobId) -> String { format!("quota {job}") }

fn prefaced(preface: Option<&String>, text: String) -> String {
    match preface { Some(preface) => format!("{preface}\n\n{text}"), None => text }
}

/// How many queued messages fit after a possible replay.
fn batch_len(earlier: Option<&Todo>, messages: &[Event]) -> usize {
    let (mut bytes, mut images) = earlier.map_or((0, 0), |todo| (images::message_bytes(&todo.text, &todo.images), todo.images.len()));
    for (count, event) in messages.iter().enumerate() {
        let files = db::images(event);
        bytes = bytes.saturating_add(images::message_bytes(&event.text, &files));
        images += files.len();
        if (bytes > images::MESSAGE_BYTES || images > images::MAX_IMAGES) && (count > 0 || earlier.is_some()) { return count; }
    }
    messages.len()
}

impl Runner {
    /// Starts the next item of the flow, once no agent works.
    pub(super) fn go_on(&mut self) -> Result<bool> {
        if self.halted.is_some() || self.roles.values().any(|live| live.turn.is_some()) { return Ok(false); }
        // Read while the recorder worked: `listen` comes to it first.
        if self.roles.values().any(Live::speaks_first) { return Ok(true); }
        if self.runtime.todo.is_none() {
            if self.flow.ready().is_some_and(|job| self.begins_itself(job)) { return Ok(false); }
            let action = match self.flow.next() {
                // Nobody else answers what the user asked for.
                Action::Idle if self.runtime.owes && self.flow.open().next().is_none() && self.runtime.rooms.is_empty() => self.flow.again().map_or(Action::Idle, Action::Coordinator),
                Action::Idle => self.next_of_queue()?,
                action => action,
            };
            self.runtime.todo = match action {
                Action::Idle => return self.goes_further(),
                Action::AskRounds => return self.ask_rounds(),
                Action::Coordinator(turn) => Some(self.lead_turn(turn)?),
                Action::Job(id) => self.job_turn(id)?,
            };
        }
        let Some(todo) = &self.runtime.todo else { return Ok(true) };
        let role = match todo.job {
            Some(id) => self.flow.job(id).context("the job of a turn is not open")?.role.clone(),
            None => COORDINATOR.to_owned(),
        };
        let job = todo.job;
        if self.is_limited(&role, self.agent_for(&role, job)) { return Ok(false); }
        if let Some(job) = job {
            let (gated, moved) = self.check_quota(job, &role)?;
            if gated { return Ok(moved); }
            if let Some(held) = self.stale(&role, job)? {
                self.start_afresh(&role, held)?;
                return Ok(true);
            }
        }
        let alternate_job = self.alternate_job(job);
        let live = self.live(&role);
        let other_agent = live.process.as_ref().is_some_and(|process| process.alternate_job != alternate_job);
        if live.process.is_some() && (live.restart || other_agent) {
            if !live.tasks.is_empty() { return self.tell_blocked(&role, job, other_agent); }
            // Before the turn begins: what the old process still says belongs to its own last one.
            self.close(&role)?;
            return Ok(true);
        }
        live.told_blocked = false;
        let mut todo = self.runtime.todo.take().unwrap_or_default();
        if let Some(id) = job {
            // The warning may have changed both the role's job and the agent whose skills resolve mentions.
            let fresh = self.job_input(id)?;
            todo.text = fresh.text;
            todo.why = todo.why.or(fresh.why);
        }
        self.begin(&role, todo)?;
        Ok(true)
    }

    /// What the session of a role holds, when a new job is better off without it: it is large and has rested for long.
    /// The Coordinator's is the user's own, and a job that was begun needs the one it has.
    fn stale(&self, role: &str, job: JobId) -> Result<Option<u64>> {
        let held = self.runtime.contexts.get(role).and_then(|context| context.used).filter(|used| *used >= LARGE);
        let has_tasks = self.roles.get(role).is_some_and(|live| !live.tasks.is_empty());
        let conn = &self.store.conn;
        if held.is_none() || has_tasks || self.alternate_job(Some(job)).is_some() || db::native(conn, &self.session, role)?.is_none()
            || db::last_turn(conn, &self.session, role, Some(job))?.is_some() { return Ok(None); }
        let rests = db::last_use(conn, &self.session, role)?.is_some_and(|at| (self.clock)() - at > COLD_MINUTES * 60_000);
        Ok(held.filter(|_| rests))
    }

    /// The next turn of a role begins a new session, with what the log knows of the old one.
    fn start_afresh(&mut self, role: &str, held: u64) -> Result<()> {
        self.atomic(|this| {
            let text = format!("{} starts a new session: the old one holds {} tokens, and after more than {COLD_MINUTES} minutes all of them would be sent again.",
                this.speaker(role), crate::crew::amount(held));
            this.event(Entry::new(Kind::Notice, &text).role(role))?;
            db::set_native(&this.store.conn, &this.session, role, None)?;
            this.runtime.contexts.remove(role);
            this.close(role)
        })
    }

    /// Background tasks end with their process, so the next turn waits for them. The user is told once.
    fn tell_blocked(&mut self, role: &str, job: Option<JobId>, other_agent: bool) -> Result<bool> {
        if std::mem::replace(&mut self.live(role).told_blocked, true) { return Ok(false); }
        let tasks: Vec<_> = self.running_tasks().into_iter().filter(|task| task.0 == role).collect();
        let with = if other_agent { format!(" with {}", self.agent_for(role, job).name()) } else { String::new() };
        let (task, stop) = if tasks.len() == 1 { ("this background task", "Stop it or wait.") } else { ("these background tasks", "Stop them or wait.") };
        let text = format!("{} has to start again{with}, but that would end {task}: {}. {stop}", self.def.called_first(role), self.task_names(&tasks));
        self.event(Entry::new(Kind::Notice, &text).role(role).job(job))?;
        Ok(true)
    }

    fn ask_rounds(&mut self) -> Result<bool> {
        if let Some(moved) = self.goal_takes_rounds()? { return Ok(moved); }
        if db::cards(&self.store.conn, &self.session)?.iter().any(|(_, _, card)| matches!(card, Card::Rounds)) { return Ok(false); }
        self.show(COORDINATOR, 0, "Three rounds of jobs are over. Go on?", &Card::Rounds)?;
        Ok(true)
    }

    pub(super) fn lead_turn(&mut self, turn: flow::Turn) -> Result<Todo> {
        self.runtime.owes = false;
        let mut todo = match turn {
            flow::Turn::Message(texts) => {
                let messages = db::waiting_messages(&self.store.conn, &self.session)?;
                let mut notes = texts.into_iter().skip(messages.len()).collect::<Vec<_>>().join("\n");
                // Flow took all the messages. Return the suffix before advancing "takes", also when replay fills a turn.
                let count = batch_len(self.runtime.unheard.as_ref(), &messages);
                for event in &messages[count..] { self.flow.apply(Input::User(event.text.clone()))?; }
                let messages = &messages[..count];
                let message = messages.iter().map(|event| event.text.as_str()).collect::<Vec<_>>().join("\n\n");
                let mut waiting = self.flow.open().peekable();
                if waiting.peek().is_some() {
                    let _ = writeln!(notes, "\nThese jobs wait. They go on only after {} or {}:", self.def.tool("crew_run"), self.def.tool("crew_continue"));
                    for (id, job) in waiting {
                        let _ = writeln!(notes, "- {id} {}: {}", job.role, report::clip(&report::flat(&job.instruction), WAITING));
                    }
                }
                if message.trim().is_empty() && !messages.is_empty() { notes.push_str("\nThe user sent only images."); }
                let agent = self.agent(COORDINATOR);
                for asked in messages.iter().filter_map(|event| prompts::instead(event.payload["asks"].as_str()?, agent)) {
                    notes.push('\n');
                    notes.push_str(&asked);
                }
                if let Some(goal) = self.runtime.goal.as_mut().filter(|goal| !goal.held) {
                    goal.told();
                    notes.push('\n');
                    notes.push_str(&prompts::goal(&self.def, &goal.text, messages.is_empty().then_some(goal.rounds)));
                }
                let numbers: Vec<String> = messages.iter().flat_map(db::image_numbers).map(crate::crew::images::mark).collect();
                if !numbers.is_empty() { let _ = write!(notes, "\nThe attached images are, in this order: {}.", numbers.join(", ")); }
                if let Some(named) = self.named(self.agent(COORDINATOR), &message) {
                    notes.push('\n');
                    notes.push_str(&named);
                }
                if let Some(brief) = prompts::coordinator_brief(&self.store, &self.paths, &self.session, self.recorder.cwd(), &message, (self.clock)()) {
                    if !notes.is_empty() { notes.push_str("\n\n"); }
                    notes.push_str(&brief);
                }
                let text = if notes.trim().is_empty() { message.clone() } else { format!("{message}\n\n{}", noise::crew_note(&notes)) };
                Todo { text, images: messages.iter().flat_map(db::images).collect(),
                    info: json!({"takes": messages.last().map(|event| event.id), "message": message,
                        "split": messages.iter().any(|event| event.payload["split"] == true)}), ..Todo::default() }
            }
            flow::Turn::Results(jobs) => {
                let message = db::message(&self.store.conn, &self.session, None)?;
                let mut text = String::from("The jobs have ended. Their results:\n\n");
                for id in &jobs {
                    let job = db::job(&self.store.conn, &self.session, *id)?;
                    let result = job.result().context("a job without a result")?;
                    let _ = writeln!(text, "{}", result.for_coordinator(RESULT));
                    if let Some(report) = job.report && report.status != result.report.status {
                        let declared = serde_json::to_value(report.status)?;
                        let _ = writeln!(text, "{} declared {}.", result.role, declared.as_str().unwrap_or_default());
                    }
                }
                for notice in self.flow.take_notices() { let _ = writeln!(text, "{notice}"); }
                if let Some(goal) = self.runtime.goal.as_mut().filter(|goal| !goal.held) {
                    goal.told();
                    let _ = writeln!(text, "The user's goal still counts: {}\nCall {} once it is met.", report::clip(&report::flat(&goal.text), 1_000), self.def.tool("crew_goal"));
                }
                let _ = write!(text, "The user's message was:\n{message}\n\nAnswer it once, in its language, and say what is left open. \
                    Do not retell the results. If more work is needed, give jobs instead of an answer.");
                Todo { text: noise::crew_note(&text), info: json!({"results": jobs, "message": message}), ..Todo::default() }
            }
        };
        if let Some(earlier) = self.runtime.unheard.take() { todo = todo.after(earlier); }
        let open = self.runtime.coordinator.coordinator_items();
        if !open.is_empty() {
            todo.info["bare"] = json!(todo.text.len());
            let open: Vec<String> = open.iter().map(|item| self.def.item(item)).collect();
            let note = format!("Your own open items:\n- {}", open.join("\n- "));
            let _ = write!(todo.text, "\n\n{}", noise::crew_note(&note));
        }
        Ok(todo)
    }

    /// Reserve a job before checking quota. Render the text only once its agent is known.
    fn job_turn(&mut self, id: JobId) -> Result<Option<Todo>> {
        let job = self.flow.job(id).context("the flow started an unknown job")?.clone();
        if db::find_job(&self.store.conn, &self.session, id)?.is_none() { self.add_job(id)?; }
        if self.runtime.given_up.remove(&id) {
            let why = format!("the quota of {} is used up", self.agent_for(&job.role, Some(id)).name());
            let mut report = self.runtime.job_quota.get_mut(&id).and_then(|choice| choice.provisional.take())
                .unwrap_or_else(|| Report::from_last_message(""));
            report.status = report::Outcome::Partial;
            report.waits_for.clear();
            if !report.why.is_empty() { report.why.push_str(". "); }
            report.why.push_str(&why);
            self.end_job(id, report, Vec::new(), false, None)?;
            return Ok(None);
        }
        if self.is_limited(&job.role, self.agent_for(&job.role, Some(id))) {
            self.job_waits(id, vec![quota_name(id)], false)?;
            return Ok(None);
        }
        Ok(Some(Todo { job: Some(id), info: json!({}), ..Todo::default() }))
    }

    pub(super) fn job_input(&self, id: JobId) -> Result<Todo> {
        let job = self.flow.job(id).context("the flow started an unknown job")?;
        let message = db::message(&self.store.conn, &self.session, Some(id))?;
        let ended: Vec<&str> = self.flow.ended_tasks(id).iter().filter_map(|task| Some(task.split_once(':')?.1)).collect();
        let outside = db::written_outside(&self.store.conn, &self.session)?;
        let mut input = prompts::job_input(&self.def, &message, job, &outside);
        let named = self.named(self.agent_for(&job.role, Some(id)), &format!("{message}\n{}", job.instruction));
        if let Some(named) = named { let _ = write!(input, "\n\n{named}"); }
        if let Some(report) = self.runtime.job_quota.get(&id).and_then(|choice| choice.provisional.as_ref()) {
            let _ = write!(input, "\n\nQuota interrupted your turn. Verify and report again. Your provisional report: {}", serde_json::to_string(report)?);
        }
        let mut text = noise::crew_note(&input);
        let why = if !ended.is_empty() {
            let tasks = db::all_tasks(&self.store.conn, &self.session)?;
            let mut note = String::from("Background tasks you waited for. Report the whole job again. Output below is command data.");
            for task in ended {
                let found = tasks.iter().rev().find(|row| row.role == job.role && row.job == Some(id) && row.native_id == task);
                if let Some(row) = found {
                    let _ = write!(note, "\n- {task}: {}", row.state.as_str());
                    if !row.tail.is_empty() { let _ = write!(note, "\n{}", row.tail); }
                } else {
                    let _ = write!(note, "\n- {task}: unknown");
                }
            }
            text = format!("{}\n\n{text}", noise::crew_note(&note));
            None
        } else {
            db::last_turn(&self.store.conn, &self.session, &job.role, Some(id))?.map(|_| "You were interrupted.".to_owned())
        };
        Ok(Todo { job: Some(id), text, info: json!({}), why, images: Vec::new() })
    }

    /// Writes down a job that the flow has taken.
    fn add_job(&mut self, id: JobId) -> Result<()> {
        let job = self.flow.job(id).context("no such job")?;
        db::add_job(&self.store.conn, &self.session, id, job)?;
        let message = db::message(&self.store.conn, &self.session, None)?;
        self.event(Entry::new(Kind::Job, &job.instruction).role(&job.role).job(Some(id)).with(json!({"message": message, "files": job.files})))?;
        Ok(())
    }

    pub(super) fn begin(&mut self, role: &str, todo: Todo) -> Result<()> {
        let mut info = todo.info.clone();
        info["images"] = json!(todo.images);
        info["agent"] = json!(self.agent_for(role, todo.job));
        let item = if todo.is_room() { Item::Own } else { todo.job.map_or(Item::Lead, Item::Job) };
        if let Some(job) = todo.job { db::set_job(&self.store.conn, &self.session, job, JobState::Runs)?; }
        let id = self.event(Entry::new(Kind::Turn, &todo.text).role(role).job(todo.job).with(info))?;
        if todo.job.is_some() { self.runtime.unsent_job = Some(id); }
        let seen = self.seen(role, item)?;
        self.live(role).turn = Some(Turn::new(id, item, todo, seen));
        let role = role.to_owned();
        self.after_commit(move |this| {
            if let Err(error) = this.start_process(&role, id) {
                if is_lost(&error) { return Err(error); }
                return this.end_turn(&role, End::Broken(format!("{error:#}")));
            }
            // One that only makes room changes no file. What another role changes meanwhile would count for both.
            if !this.live(&role).turn.as_ref().is_some_and(|turn| turn.todo.is_room()) { this.open_turn(&role, id)?; }
            let live = this.live(&role);
            if live.turn.is_none() { return Ok(()); }
            live.read_all();
            if live.speaks_first() { return this.end_turn(&role, End::Unsent); }
            if this.runtime.unsent_job == Some(id) {
                this.atomic(|this| { this.runtime.unsent_job = None; Ok(()) })?;
            }
            if let Err(error) = this.send(&role) {
                if is_lost(&error) { return Err(error); }
                if error.is::<driver::FrameTooLarge>() && let Some(turn) = &mut this.live(&role).turn {
                    turn.todo.info["too_large"] = json!(true);
                }
                this.close(&role)?;
                this.end_turn(&role, End::Broken(format!("{error:#}")))?;
            }
            Ok(())
        })
    }

    /// What the `@` words of a text mean for this agent. The Coordinator's has said what it knows.
    pub(super) fn named(&self, agent: AgentKind, text: &str) -> Option<String> {
        let live = self.runtime.coordinator_commands.as_deref().filter(|_| agent == self.agent(COORDINATOR));
        mentions::note(&self.paths, agent, self.recorder.cwd(), text, live.unwrap_or_default())
    }

    /// What frag knows from earlier turns of the same job, or of the Coordinator.
    pub(super) fn seen(&self, role: &str, item: Item) -> Result<Seen> {
        Ok(match item {
            Item::Job(id) => db::job(&self.store.conn, &self.session, id)?.seen,
            _ if role == COORDINATOR => self.runtime.coordinator.clone(),
            _ => Seen::default(),
        })
    }

    fn send(&mut self, role: &str) -> Result<()> {
        let writable = if self.agent(role) == AgentKind::Codex && self.def.mode == Mode::Auto && self.def.roles[role].access != Access::Read { self.own_trees() } else { Vec::new() };
        let Some(Live { process: Some(process), turn: Some(turn), task_wakeup, .. }) = self.roles.get_mut(role) else { bail!("the agent for this turn does not run") };
        *task_wakeup = None;
        process.unused = false;
        let todo = &turn.todo;
        if todo.is_room() { return process.driver.make_room(); }
        if let Some(command) = todo.info.get("command") {
            return process.driver.run_command(command["name"].as_str().unwrap_or_default(), command["args"].as_str().unwrap_or_default());
        }
        let text = match &todo.why {
            Some(why) => noise::crew_note(&format!("{why} Look at what is already done, then finish it. frag did not carry out those of its \
                tools that you called in a turn that was interrupted. This is what you were given:\n\n{}", todo.text)),
            None => todo.text.clone(),
        };
        let later: Vec<&str> = todo.info["later"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let text = if later.is_empty() { text } else {
            let note = format!("What you gave to {} before is in the queue. Do not do it now, and do not give it again:\n- {}", self.def.tool("crew_later"), later.join("\n- "));
            format!("{text}\n\n{}", noise::crew_note(&note))
        };
        process.driver.send(TurnInput { text: prefaced(self.runtime.prefaces.get(role), text), images: todo.images.clone(), writable })?;
        self.preface_sent(role)
    }

    /// The agent has it. Lost would be worse than given twice, so it is kept until then.
    fn preface_sent(&mut self, role: &str) -> Result<()> {
        if !self.runtime.prefaces.contains_key(role) { return Ok(()); }
        self.atomic(|this| {
            this.runtime.prefaces.remove(role);
            Ok(())
        })
    }

    /// Tells the agent more in the same turn.
    pub(super) fn send_more(&mut self, role: &str, id: i64, text: String) -> Result<()> {
        if self.live(role).restart {
            self.start_process(role, id)?;
            self.open_tools(role, id)?;
        }
        let text = prefaced(self.runtime.prefaces.get(role), text);
        self.live(role).process.as_mut().context("the agent does not run")?.driver.send(text.into())?;
        self.preface_sent(role)
    }

    /// From now on its tools work and changes count for this turn. One that cannot be recorded ends.
    pub(super) fn open_turn(&mut self, role: &str, id: i64) -> Result<()> {
        let role = role.to_owned();
        self.after_commit(move |this| {
            // First the tools: an agent that woke by itself works already.
            this.open_tools(&role, id)?;
            this.with_record(move |recorder| recorder.begin(id), move |this, begun| {
                let Err(error) = begun else { return Ok(()) };
                this.close(&role)?;
                this.end_turn(&role, End::Broken(format!("frag could not record the files: {error:#}")))
            })
        })
    }

    fn open_tools(&mut self, role: &str, id: i64) -> Result<()> {
        let live = self.live(role);
        if live.turn.as_ref().is_some_and(|turn| turn.item == Some(Item::Own)) { return Ok(()); }
        let driver = live.process.as_ref().context("the agent does not run")?.id.clone();
        calls::begin_turn(&self.store, &Caller { solo: self.def.solo, session: self.session.clone(), role: role.into(), driver }, &id.to_string())
    }

    /// The skills each helper has and this agent has not, as their folders say now.
    fn skills_of_helpers(&self, agent: AgentKind) -> Vec<(String, Vec<String>)> {
        let cwd = self.recorder.cwd();
        let own = skills::skill_files(&self.paths, agent, cwd);
        self.def.helpers().filter(|(_, helper)| helper.agent != agent).map(|(name, helper)| {
            (name.clone(), skills::skill_files(&self.paths, helper.agent, cwd).into_keys().filter(|skill| !own.contains_key(skill)).collect())
        }).collect()
    }

    /// Starts the agent of a role, if it does not run, with the native session it had.
    pub(super) fn start_process(&mut self, role: &str, turn: i64) -> Result<()> {
        let job = self.live(role).turn.as_ref().and_then(|turn| turn.todo.job);
        let alternate = self.alternate(job);
        let alternate_job = self.alternate_job(job);
        let live = self.live(role);
        if live.process.as_ref().is_some_and(|process| process.alternate_job != alternate_job) {
            live.restart = true;
        }
        if self.live(role).restart { self.close(role)?; }
        if self.live(role).process.is_some() { return Ok(()); }
        let (mut def, id) = (self.def.roles[role].clone(), uuid::Uuid::new_v4().to_string());
        if let Some(agent) = alternate {
            def.agent = agent;
            def.model.clear();
            def.effort.clear();
        }
        let mut prompt = prompts::prompt(&self.def, role, &def);
        if self.def.solo && role == COORDINATOR { prompt.push_str(&prompts::theirs(&self.skills_of_helpers(def.agent))); }
        let start = |resume: Option<&str>| (self.start)(RoleStart { role, def: &def, mode: self.def.mode, cwd: self.recorder.cwd(), resume,
            prompt: &prompt, driver_id: &id, session: &self.session, solo: self.def.solo });
        let old = match alternate_job {
            Some(job) => self.runtime.job_quota[&job].native.clone(),
            None => db::native(&self.store.conn, &self.session, role)?,
        };
        let resumed = match old.as_deref().map(|old| start(Some(old))) {
            Some(Err(error)) => {
                let text = format!("{} could not go on with its session, so it starts a new one: {error:#}", self.def.called_first(role));
                self.event(Entry::new(Kind::Notice, &text).role(role))?;
                None
            }
            started => started.transpose()?,
        };
        let is_new = resumed.is_none();
        let mut driver = match resumed { Some(driver) => driver, None => start(None)? };
        let native = driver.native_id().context("the agent gave no session id")?.to_owned();
        let commands = (role == COORDINATOR).then(|| driver.commands().ok()).flatten().filter(|list| !list.is_empty());
        let process = Process { driver, id, agent: def.agent, alternate_job, unused: is_new };
        self.atomic(|this| {
            if role == COORDINATOR { this.runtime.coordinator_commands = commands; }
            let text = this.introduce(role, &native, is_new, turn, &process)?;
            let preface = this.runtime.prefaces.entry(role.to_owned()).or_default();
            if is_new { preface.clear(); }
            if !preface.is_empty() && !text.is_empty() { preface.push_str("\n\n"); }
            preface.push_str(&text);
            if preface.is_empty() { this.runtime.prefaces.remove(role); }
            Ok(())
        })?;
        self.live(role).process = Some(process);
        Ok(())
    }

    /// Notes the native session of a role and gives the text for its first message.
    fn introduce(&mut self, role: &str, native: &str, is_new: bool, turn: i64, process: &Process) -> Result<String> {
        let (conn, session, agent) = (&self.store.conn, &self.session, process.agent);
        let mut parts = Vec::new();
        if role == COORDINATOR {
            // The user's own session: it stands in the list, and what is in the session already goes on in it.
            let link = if is_new {
                let before: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM segments g JOIN crews c ON c.session_id=g.session_id
                    WHERE g.session_id=?1 AND COALESCE(g.started_at,g.last_activity_at,0)<c.created_at)", [session], |row| row.get(0))?;
                let link = open::link_native(&self.store, session, agent, native, false)?;
                self.runtime.natives.get_or_insert_default().insert(segment_id(agent, native));
                before.then_some(link)
            } else if self.runtime.prefaces.get(role).is_none_or(|text| !text.contains("[frag:"))
                && open::by_id(&self.paths, &self.store, session, agent, native)?.is_some_and(|known| known.news) {
                Some(open::link_native(&self.store, session, agent, native, true)?)
            } else {
                None
            };
            parts.extend(link.map(|link| open::link_line(&link)));
        } else {
            db::hide_native(conn, session, role, agent, native)?;
        }
        if is_new {
            if process.alternate_job.is_none() { self.runtime.contexts.remove(role); }
            if let Some(job) = process.alternate_job {
                self.runtime.job_quota.get_mut(&job).context("missing quota choice")?.native = Some(native.into());
            } else {
                db::set_native(conn, session, role, Some(native))?;
            }
            let earlier: Vec<Event> = db::events(conn, session, 0)?.into_iter().filter(|event| event.id < turn && (role == COORDINATOR || event.id > self.runtime.turned))
                .filter_map(|mut event| {
                    // Before the change the texts of frag spoke of the other kind. What the user wrote counts still.
                    if event.kind == Kind::Turn && event.id <= self.runtime.turned {
                        event.text = event.payload["message"].as_str().filter(|_| event.payload["results"].is_null())?.to_owned();
                    }
                    Some(event)
                }).collect();
            parts.extend(transcript::seed(&earlier, role, &self.scrubber).map(|seed| noise::crew_note(&seed)));
        }
        Ok(parts.join("\n\n"))
    }

    /// Ends a role's process and the tasks it left running.
    pub(super) fn close(&mut self, role: &str) -> Result<()> { self.close_until(role, None) }

    /// The agent stops its tasks itself first, until `end`: they can run outside the group of its process.
    pub(super) fn close_until(&mut self, role: &str, end: Option<Instant>) -> Result<()> {
        let role = role.to_owned();
        self.after_commit(move |this| {
            let tasks: Vec<_> = this.running_tasks().into_iter().filter(|task| task.0 == role).collect();
            let mut left = this.stop_tasks(&tasks, end.unwrap_or_else(|| Instant::now() + STOP_LIMIT));
            // Nothing that these two run outlives their process: frag ends what Copilot leaves behind.
            if this.roles.get(&role).and_then(|live| live.process.as_ref()).is_some_and(|process| matches!(process.agent, AgentKind::Agy | AgentKind::Copilot)) { left.clear(); }
            let live = this.live(&role);
            live.restart = false;
            // What ran and how it ended counts also when frag had not come to that yet.
            live.read_ahead();
            let told: Vec<_> = std::mem::take(&mut live.events).into_iter()
                .filter(|event| matches!(event, DriverEvent::Answered { .. } | DriverEvent::Runs { .. } | DriverEvent::TaskFinished { .. } | DriverEvent::CommandEnd { .. } | DriverEvent::SubagentEnded { .. })).collect();
            let process = live.process.take();
            let unused = process.as_ref().is_some_and(|process| process.unused && process.alternate_job.is_none());
            let ended = process.map_or(Ok(()), |process| process.driver.shutdown());
            this.atomic(|this| {
                if unused { db::set_native(&this.store.conn, &this.session, &role, None)?; }
                if role == COORDINATOR { this.runtime.coordinator_commands = None; }
                if let Err(error) = ended { this.event(Entry::new(Kind::Error, &format!("{error:#}")).role(&role))?; }
                for event in told { this.heard(&role, event)?; }
                this.subagents_gone(&role, false)?;
                this.close_tasks(&role, &left)
            })
        })
    }

    /// Ends the turn of a role: its tools at once, then the recorder, then all that comes of it in one transaction.
    pub(super) fn end_turn(&mut self, role: &str, end: End) -> Result<()> {
        self.thought(role, false)?;
        let Some(turn) = &self.live(role).turn else { return Ok(()) };
        let (id, own) = (turn.id, turn.item == Some(Item::Own));
        if !own { calls::end_turn(&self.store, &self.session)?; }
        let role = role.to_owned();
        self.after_commit(move |this| {
            let late = this.tasks_of(&role, id);
            this.with_record(move |recorder| {
                let changes = if recorder.open_turns().contains(&id) { recorder.end(id)? } else { Default::default() };
                // What a background task changes from now on is still the work of this turn's job.
                let late = late.iter().try_for_each(|task| recorder.begin(*task));
                Ok((changes, late.err()))
            }, move |this, changes| this.finish_turn(&role, end, changes))
        })
    }

    fn finish_turn(&mut self, role: &str, end: End, recorded: Result<(Changes, Option<anyhow::Error>)>) -> Result<()> {
        let Some(mut turn) = self.live(role).turn.take() else { return Ok(()) };
        self.not_added(role);
        if self.runtime.unsent_job == Some(turn.id) { self.runtime.unsent_job = None; }
        let item = turn.item.unwrap_or(Item::Own);
        // A call of the crew's tools can still be on its way. It names only the process, so the next turn gets another one.
        if turn.cut || !turn.crew_calls.is_empty() || !matches!(end, End::Done | End::Unsent) { self.live(role).restart = true; }
        let ((mut files, refs), error) = match recorded {
            Ok(recorded) => recorded,
            Err(error) => (Default::default(), Some(error)),
        };
        let unsent = matches!(end, End::Unsent);
        // What changed before the agent got its text is not the work of its job.
        let job = turn.todo.job.filter(|_| !unsent);
        let error = error.map_or_else(String::new, |error| format!("frag could not record the changes: {error:#}"));
        let theirs: BTreeSet<PathBuf> = std::mem::take(&mut turn.of_others).into_iter().chain(self.paths_of_other_tasks(turn.id)).collect();
        files.retain(|file| self.names(&turn.named, &file.path) || !self.names(&theirs, &file.path));
        for open in std::mem::take(&mut turn.requests).into_values() { self.withdraw(&open)?; }
        if !files.is_empty() || !refs.is_empty() {
            let text = files.iter().map(|file| format!("{} {} +{} -{}", file.status, file.path.display(), file.added, file.removed))
                .chain(refs.iter().map(|moved| format!("moved {}", moved.name))).collect::<Vec<_>>().join("\n");
            self.event(Entry::new(Kind::Changes, &text).role(role).job(job).parent(turn.id).with(json!({"files": files, "refs": refs})))?;
        }
        if !error.is_empty() { self.event(Entry::new(Kind::Error, &error).role(role).job(job).parent(turn.id))?; }
        self.count_tokens(role, turn.tokens)?;
        let mut info = json!({"tokens": turn.tokens});
        if unsent { info["unsent"] = json!(true); }
        if self.flow.stopped() { info["stopped"] = json!(true); }
        self.event(Entry::new(Kind::TurnEnd, "").role(role).job(turn.todo.job).parent(turn.id).with(info))?;
        if unsent {
            if turn.todo.is_room() {
                let text = format!("{} began to work by itself, so it made no room.", self.speaker(role));
                return self.event(Entry::new(Kind::Notice, &text).role(role)).map(drop);
            }
            if let Some(job) = turn.todo.job { db::set_job(&self.store.conn, &self.session, job, JobState::Waits)?; }
            self.runtime.todo = Some(turn.todo);
            return Ok(());
        }

        let others: Vec<PathBuf> = self.no_tests(role, &files).into_iter().filter(|path| !turn.seen.facts.no_tests.contains(path)).collect();
        self.tell_no_tests(role, &others)?;
        turn.seen.facts.no_tests.extend(others);
        turn.seen.facts.changes(files, refs);
        // Also what the job changed before a pause.
        // What a tester writes outside the project is a help of its own and needs no check.
        let helps = self.def.roles.get(role).is_some_and(|role| role.access == Access::Tests);
        let changed = !turn.seen.facts.changed.is_empty() || !helps && !turn.seen.facts.outside.is_empty();
        self.live(role).commands.clear();
        turn.seen.facts.background = self.background_for(role, turn.todo.job);
        match item {
            Item::Own => self.end_own(role, turn, end)?,
            Item::Lead => self.end_lead(turn, end)?,
            Item::Job(id) => self.end_job_turn(role, id, turn, end, changed)?,
        }
        Ok(())
    }

    /// Writes down the last message of a turn once, and gives its event. Without one it said nothing.
    fn say(&self, role: &str, turn: &Turn, kind: Kind) -> Result<Option<i64>> {
        let text = turn.last_words();
        if text.trim().is_empty() || kind == Kind::Said && turn.said.is_some() { return Ok(turn.said); }
        let open = if kind == Kind::Answer { self.runtime.coordinator.coordinator_items() } else { Vec::new() };
        let info = json!({"open": open});
        self.instead(turn.said, info, |info| Entry::new(kind, &text).role(role).job(turn.todo.job).parent(turn.id).with(info)).map(Some)
    }

    /// The log has a message once: as progress until it turns out to be the answer or the result, whose `info` then
    /// names the event it stands for. A window that has read that drops it.
    fn instead<'a>(&self, said: Option<i64>, mut info: Value, entry: impl FnOnce(Value) -> Entry<'a>) -> Result<i64> {
        if let Some(said) = said { info["said"] = json!(said); }
        // First the new one: SQLite can give the number of the last event again.
        let id = self.event(entry(info))?;
        if let Some(said) = said { db::unsay(&self.store.conn, &self.session, said)?; }
        Ok(id)
    }

    /// Ends a turn the agent began itself while something else ran.
    fn end_own(&mut self, role: &str, turn: Turn, end: End) -> Result<()> {
        let no_tests = turn.seen.facts.no_tests.clone();
        if role != COORDINATOR && !no_tests.is_empty() {
            self.update_seen(role, None, |seen| for path in no_tests {
                if !seen.facts.no_tests.contains(&path) { seen.facts.no_tests.push(path); }
            })?;
        }
        if let End::Broken(why) = &end && self.halted != Some(State::Done) {
            self.event(Entry::new(Kind::Error, why).role(role).parent(turn.id))?;
        }
        let whole = matches!(end, End::Done) && !turn.cut && turn.failure.is_empty();
        if turn.todo.is_room() {
            let why = if turn.limit.is_some() { "its quota is used up".into() } else { report::clip(&report::flat(&turn.last_words()), WAITING) };
            if turn.made_room || !whole && turn.limit.is_none() { return Ok(()); }
            let why = if why.is_empty() { why } else { format!(": {why}") };
            return self.event(Entry::new(Kind::Notice, &format!("{} made no room in its context{why}", self.speaker(role))).role(role)).map(drop);
        }
        let answers = role == COORDINATOR && whole && !self.only_tells(&turn);
        if turn.last_words() == turn.failure { return Ok(()); }
        self.say(role, &turn, if answers { Kind::Answer } else { Kind::Said }).map(drop)
    }

    /// What the Coordinator says about the end of a task is no answer to the user. In Solo it is: the user talks with the
    /// agent itself, which may have promised to tell.
    fn only_tells(&self, turn: &Turn) -> bool { turn.todo.info["task_wakeup"] == true && !self.def.solo }

    fn end_lead(&mut self, mut turn: Turn, end: End) -> Result<()> {
        let stopped = self.flow.stopped();
        self.divided(&mut turn)?;
        let failure = match &end { End::Broken(why) => why, _ => &turn.failure };
        if !stopped && !failure.is_empty() { self.runtime.coordinator.interrupted = failure.clone(); }
        let later = match (&end, turn.limit) {
            _ if stopped => None,
            (End::Later(why), _) => Some(why.clone()),
            (_, Some(resets_at)) => {
                self.limit(COORDINATOR, self.agent_for(COORDINATOR, None), resets_at)?;
                Some("The quota was used up.".into())
            }
            _ => None,
        };
        if let Some(why) = later {
            self.say(COORDINATOR, &turn, Kind::Said)?;
            turn.todo.why = Some(why);
            self.runtime.todo = Some(turn.todo);
            return Ok(());
        }
        // An agent that has to sign in first, for example, may not even have got its text.
        let unheard = !stopped && !matches!(end, End::Interrupted) && turn.todo.info["too_large"] != true
            && !failure.is_empty() && !turn.todo.text.is_empty() && turn.todo.info.get("command").is_none()
            && (turn.last_words().trim().is_empty() || turn.last_words() == *failure)
            && !db::worked_since(&self.store.conn, &self.session, turn.id, turn.task_through)?;
        let failure = report::clip(failure, WAITING);
        // The words of a turn that failed are no answer.
        let failed = turn.cut && !turn.failure.is_empty();
        let mut gave = false;
        let mut kind = if stopped || failed || self.only_tells(&turn) { Kind::Said } else { Kind::Answer };
        if let End::Broken(reason) = &end {
            kind = Kind::Said;
            self.event(Entry::new(Kind::Error, &format!("{} broke off: {reason}", self.def.lead_first())).role(COORDINATOR).parent(turn.id))?;
            if !unheard { self.flow.apply(Input::Notice(format!("Your last turn broke off: {failure}")))?; }
        } else if !stopped && !failed {
            for (_, call) in calls::of_turn(&self.store.conn, &self.session, &turn.id.to_string(), Some(&turn.own_tools))? {
                gave = true;
                match call {
                    // The user can turn a role off meanwhile.
                    Call::Run(job) if !self.def.roles.contains_key(&job.role) => {
                        self.notice(&format!("The role {} is turned off. Its job was not done: {}", job.role, report::clip(&job.instruction, 1_000)))?;
                        continue;
                    }
                    Call::Run(job) => {
                        if let Some(id) = self.flow.apply(Input::Run(job))? { self.add_job(id)?; }
                    }
                    Call::Continue {} => {
                        self.flow.apply(Input::Continue)?;
                    }
                    Call::Cancel { job } => {
                        // It can be called twice for the same job.
                        if self.flow.apply(Input::Cancel(job)).is_ok() { self.drop_job(job)?; }
                        continue;
                    }
                    Call::Ask { question, options } => {
                        self.event(Entry::new(Kind::Question, &question).role(COORDINATOR).parent(turn.id).with(json!({"options": options})))?;
                    }
                    Call::Goal { status, why } => {
                        self.judged_goal(status, &why)?;
                        continue;
                    }
                    Call::Later { .. } | Call::Report(_) | Call::Diff { .. } => continue,
                }
                // The answer comes with the results, or after the user's.
                kind = Kind::Said;
            }
        }
        let retry = unheard && db::waiting_messages(&self.store.conn, &self.session)?.first()
            .is_some_and(|next| batch_len(Some(&turn.todo), std::slice::from_ref(next)) == 0);
        if retry {
            let text = format!("The {} paused because {} failed before starting. Resume to retry this turn before the queued messages.", self.def.whole(), self.def.lead());
            self.event(Entry::new(Kind::Notice, &text).parent(turn.id))?;
        } else if unheard {
            self.event(Entry::new(Kind::Notice, &format!("{} did nothing in this turn. What it was given goes along with your next message.", self.def.lead_first())).parent(turn.id))?;
            self.flow.apply(Input::Notice(format!("Your last turn failed before you did anything: {failure}. What it was about comes first here, as you may not have got it. Do it now, unless a later message says otherwise.")))?;
            self.runtime.unheard = Some(turn.todo.clone());
        }
        self.live(COORDINATOR).hits.clear();
        if !stopped {
            let acted = gave || db::acted(&self.store.conn, &self.session, turn.id)?;
            self.goal_after(!failure.is_empty(), acted)?;
        }
        // What waits may need what this turn was to do. An answer makes up for one that failed before.
        if !stopped && (failed || !failure.is_empty()) {
            self.runtime.queue.hold(Held::Failed);
        } else if kind == Kind::Answer && self.runtime.queue.held == Some(Held::Failed) {
            self.runtime.queue.held = None;
        }
        if kind == Kind::Answer && turn.failure.is_empty() && !turn.last_words().trim().is_empty() { self.runtime.coordinator.interrupted.clear(); }
        if turn.last_words() != turn.failure {
            self.say(COORDINATOR, &turn, kind)?;
        } else if kind == Kind::Answer && turn.failure.is_empty() {
            self.event(Entry::new(Kind::Notice, &format!("{} ended without an answer.", self.def.lead_first())).parent(turn.id))?;
        }
        if retry {
            // Keep the flow slot and the exact input. Rebuilding it from the queued suffix would retry in a loop.
            self.halted = Some(State::Paused);
            turn.todo.why = None;
            self.runtime.todo = Some(turn.todo);
        } else {
            self.flow.apply(Input::CoordinatorDone)?;
        }
        Ok(())
    }

    /// Puts what the Coordinator gave to crew_later into the queue, however its turn ended: it was told that this is done.
    fn divided(&mut self, turn: &mut Turn) -> Result<()> {
        let mut known: Vec<String> = turn.todo.info["later"].as_array().into_iter().flatten().filter_map(Value::as_str).map(report::flat).collect();
        for (_, call) in calls::of_turn(&self.store.conn, &self.session, &turn.id.to_string(), Some(&turn.own_tools))? {
            let Call::Later { task } = call else { continue };
            // Once is enough, also when it goes on with a turn that gave this part already.
            let flat = report::flat(&task);
            if known.contains(&flat) { continue; }
            known.push(flat);
            if let Err(error) = self.waits_behind(&task, json!({"images": [], "split": true})) {
                self.notice(&format!("A part of your message was not put into the queue, because {error:#}: {task}"))?;
                continue;
            }
            if self.flow.stopped() { self.runtime.queue.hold(Held::Stopped); }
            if !turn.todo.info["later"].is_array() { turn.todo.info["later"] = json!([]); }
            if let Some(later) = turn.todo.info["later"].as_array_mut() { later.push(json!(task)); }
        }
        Ok(())
    }

    pub(super) fn drop_job(&mut self, id: JobId) -> Result<()> {
        self.end_choice(id)?;
        db::set_job(&self.store.conn, &self.session, id, JobState::Stopped)
    }

    fn end_job_turn(&mut self, role: &str, id: JobId, mut turn: Turn, end: End, changed: bool) -> Result<()> {
        turn.seen.tokens += turn.tokens;
        let calls = calls::of_turn(&self.store.conn, &self.session, &turn.id.to_string(), Some(&turn.own_tools))?;
        let reported = calls.iter().any(|(_, call)| matches!(call, Call::Report(_)));
        // What broke a turn counts also after a report, but not when the job gets another turn for the same text.
        let again = matches!(end, End::Later(_)) || turn.limit.is_some();
        let failure = match &end { End::Broken(why) => why, _ => &turn.failure };
        if !again && !failure.is_empty() && !self.flow.stopped() { turn.seen.interrupted = failure.clone(); }
        db::set_seen(&self.store.conn, &self.session, id, &turn.seen)?;
        if self.flow.stopped() {
            self.say(role, &turn, Kind::Said)?;
            self.drop_job(id)?;
            self.flow.apply(Input::JobDone { job: id, changed: false, finished: false, waits_for: Vec::new() })?;
            return Ok(());
        }
        let report = calls::report(&calls, &turn.last_words());
        let said = if reported { self.say(role, &turn, Kind::Said)? } else { turn.said }.filter(|_| report.did.trim() == turn.last_words().trim());
        match end {
            End::Later(why) => {
                turn.todo.why = Some(why);
                self.runtime.todo = Some(turn.todo);
                return Ok(());
            }
            _ if turn.limit.is_some() => {
                if reported { self.runtime.job_quota.entry(id).or_default().provisional = Some(report); }
                self.limit(role, self.agent_for(role, Some(id)), turn.limit.flatten())?;
                return self.job_waits(id, vec![quota_name(id)], changed);
            }
            End::Broken(_) | End::Interrupted => return self.end_job(id, report, Vec::new(), changed, said),
            End::Done if turn.cut || !turn.failure.is_empty() => return self.end_job(id, report, Vec::new(), changed, said),
            _ => {}
        }
        if let Some(choice) = self.runtime.job_quota.get_mut(&id) { choice.provisional = None; }
        let agent = self.agent_for(role, Some(id));
        self.live(role).hits.remove(&agent);
        let waits = report.waits_for.iter().filter(|task| self.awaits_task(role, id, &turn, task))
            .map(|task| task_name(role, task)).collect();
        self.end_job(id, report, waits, changed, said)
    }

    pub(super) fn job_waits(&mut self, id: JobId, waits_for: Vec<String>, changed: bool) -> Result<()> {
        db::set_job(&self.store.conn, &self.session, id, JobState::Waits)?;
        self.flow.apply(Input::JobDone { job: id, changed, finished: false, waits_for })?;
        Ok(())
    }

    /// Ends a job with its report, unless it waits for background tasks. `said`: the event that has the report's words already.
    fn end_job(&mut self, id: JobId, report: Report, waits_for: Vec<String>, changed: bool, said: Option<i64>) -> Result<()> {
        if !waits_for.is_empty() { return self.job_waits(id, waits_for, changed); }
        self.end_choice(id)?;
        db::set_report(&self.store.conn, &self.session, id, &report)?;
        let stored = db::job(&self.store.conn, &self.session, id)?;
        let result = stored.result().context("a job without a result")?;
        db::set_job(&self.store.conn, &self.session, id, result.report.status.into())?;
        let payload = stored.result_payload().context("a job without a result")?;
        self.instead(said, payload, |info| Entry::new(Kind::Result, &report.did).role(&result.role).job(Some(id)).with(info))?;
        self.flow.apply(Input::JobDone { job: id, changed, finished: result.finished(), waits_for })?;
        Ok(())
    }
}
