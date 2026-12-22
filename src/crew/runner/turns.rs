//! The turns of the roles: what they are given, their start and their end.

use super::*;
use crate::crew::calls::{self, Call, Caller};
use crate::crew::db::{Card, Event, JobState, Seen};
use crate::crew::def::Access;
use crate::crew::driver::TurnInput;
use crate::crew::flow::{self, Action, Input};
use crate::crew::policy;
use crate::crew::prompts;
use crate::crew::report::{self, JobResult, Outcome, Report};
use crate::crew::transcript;
use crate::noise;
use anyhow::Context;
use requests::Open;
use serde_json::{Value, json};
use std::fmt::Write;

/// Characters of one job's result for the Coordinator.
const RESULT: usize = 4_000;
/// Characters of a waiting job in the Coordinator's message.
const WAITING: usize = 300;

/// What a turn is given. It is kept until the turn has ended, for the case that it has to go on later.
#[derive(Clone, Default)]
pub(super) struct Todo {
    pub job: Option<JobId>,
    pub text: String,
    pub images: Vec<PathBuf>,
    /// `takes`: the last message of the user it answers. `message`: the text of those messages. `results`: the jobs
    /// it is about. `command`: a slash command instead of a text.
    pub info: Value,
    /// Why it goes on.
    pub why: Option<String>,
}

impl Todo {
    pub fn again(event: &Event) -> Self {
        Self { job: event.job, text: event.text.clone(), images: db::images(event), info: event.payload.clone(),
            why: Some("You were interrupted.".into()) }
    }

    pub fn command(name: &str, args: &str) -> Self {
        Self { text: format!("/{name} {args}").trim_end().into(), info: json!({"command": {"name": name, "args": args}}), ..Self::default() }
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
    /// Why the agent could not finish.
    pub failure: String,
    pub requests: BTreeMap<String, Open>,
    /// The reasons of frag's own refusals, which the agent's process reports again.
    pub told: Vec<String>,
    pub tools: BTreeSet<String>,
    /// Those of `tools` that are frag's own for the crew.
    pub crew_calls: BTreeSet<String>,
    /// An interrupt or an error ended it.
    pub cut: bool,
    pub ended_tasks: BTreeSet<String>,
    pub seen: Seen,
    pub tokens: super::super::Tokens,
    /// The quota is used up, until then if the agent says so.
    pub limit: Option<Option<i64>>,
    /// How often the agent ended because of a refusal.
    pub refusals: u32,
    /// Milliseconds without a sign of life.
    pub silent: i64,
}

impl Turn {
    pub fn new(id: i64, item: Item, todo: Todo, seen: Seen) -> Self { Self { id, item: Some(item), todo, seen, ..Self::default() } }

    fn last_words(&self) -> String { if self.text.is_empty() { self.parts.clone() } else { self.text.clone() } }
}

pub(super) enum End {
    Done,
    /// The agent failed.
    Broken(String),
    /// frag ended it, and it goes on later.
    Later(String),
}

/// A task of a role in the flow. Two agents can give the same name.
pub(super) fn task_name(role: &str, id: &str) -> String { format!("{role}:{id}") }

/// What a job of a role without quota waits for; no role's name has a space.
pub(super) fn quota_name(job: JobId) -> String { format!("quota {job}") }

impl Runner {
    /// Starts the next item of the flow, once no agent works.
    pub(super) fn go_on(&mut self) -> Result<bool> {
        if self.halted.is_some() || self.roles.values().any(|live| live.turn.is_some()) { return Ok(false); }
        if self.todo.is_none() {
            self.todo = match self.flow.next() {
                Action::Idle => return Ok(false),
                Action::AskRounds => return self.ask_rounds(),
                Action::Coordinator(turn) => Some(self.lead_turn(turn)?),
                Action::Job(id) => self.job_turn(id)?,
            };
        }
        let Some(todo) = &self.todo else { return Ok(true) };
        let role = match todo.job {
            Some(id) => self.flow.job(id).context("the job of a turn is not open")?.role.clone(),
            None => COORDINATOR.to_owned(),
        };
        if self.limits.contains_key(&role) { return Ok(false); }
        let todo = self.todo.take().unwrap_or_default();
        self.begin(&role, todo)?;
        Ok(true)
    }

    fn ask_rounds(&mut self) -> Result<bool> {
        if db::cards(&self.store.conn, &self.session)?.iter().any(|(_, _, card)| matches!(card, Card::Rounds)) { return Ok(false); }
        self.save_flow()?;
        self.show(COORDINATOR, 0, "Three rounds of jobs are over. Go on?", &Card::Rounds)?;
        Ok(true)
    }

    fn lead_turn(&mut self, turn: flow::Turn) -> Result<Todo> {
        Ok(match turn {
            flow::Turn::Message(texts) => {
                let messages = db::waiting_messages(&self.store.conn, &self.session)?;
                let message = messages.iter().map(|event| event.text.as_str()).collect::<Vec<_>>().join("\n\n");
                let mut notes = texts.into_iter().skip(messages.len()).collect::<Vec<_>>().join("\n");
                let mut waiting = self.flow.open().peekable();
                if waiting.peek().is_some() {
                    notes.push_str("\nThese jobs wait. They go on only after crew_run or crew_continue:\n");
                    for (id, job) in waiting {
                        let _ = writeln!(notes, "- {id} {}: {}", job.role, report::clip(&report::flat(&job.instruction), WAITING));
                    }
                }
                if message.trim().is_empty() { notes.push_str("\nThe user sent only images."); }
                if let Some(brief) = prompts::coordinator_brief(&self.store, &self.paths, &self.session, self.recorder.cwd(), &message, (self.clock)()) {
                    if !notes.is_empty() { notes.push_str("\n\n"); }
                    notes.push_str(&brief);
                }
                let text = if notes.trim().is_empty() { message.clone() } else { format!("{message}\n\n{}", noise::crew_note(&notes)) };
                Todo { text, images: messages.iter().flat_map(db::images).collect(),
                    info: json!({"takes": messages.last().map(|event| event.id), "message": message}), ..Todo::default() }
            }
            flow::Turn::Results(jobs) => {
                let message = db::message(&self.store.conn, &self.session, None)?;
                let mut text = String::from("The jobs have ended. Their results:\n\n");
                for id in &jobs {
                    let result = db::job(&self.store.conn, &self.session, *id)?.result().context("a job without a result")?;
                    let _ = writeln!(text, "{}", result.for_coordinator(RESULT));
                }
                for notice in self.flow.take_notices() { let _ = writeln!(text, "{notice}"); }
                let _ = write!(text, "The user's message was:\n{message}\n\nAnswer it once, in its language, and say what is left open. \
                    Do not retell the results. If more work is needed, give jobs instead of an answer.");
                Todo { text: noise::crew_note(&text), info: json!({"results": jobs, "message": message}), ..Todo::default() }
            }
        })
    }

    /// The text of a job's next turn; none when it cannot run now.
    fn job_turn(&mut self, id: JobId) -> Result<Option<Todo>> {
        let job = self.flow.job(id).context("the flow started an unknown job")?.clone();
        if db::find_job(&self.store.conn, &self.session, id)?.is_none() { self.add_job(id)?; }
        if self.given_up.remove(&id) {
            let why = format!("the quota of {} is used up", self.agent(&job.role).name());
            self.end_job(id, Report { why, ..Report::from_last_message("") }, Vec::new(), false)?;
            return Ok(None);
        }
        if self.limits.contains_key(&job.role) {
            self.job_waits(id, vec![quota_name(id)], false)?;
            return Ok(None);
        }
        let message = db::message(&self.store.conn, &self.session, Some(id))?;
        let ended: Vec<&str> = self.flow.ended_tasks(id).iter().filter_map(|task| Some(task.split_once(':')?.1)).collect();
        let why = if !ended.is_empty() {
            Some(format!("The background tasks you waited for have ended: {}. Read their output and report the whole job again.", ended.join(", ")))
        } else {
            db::last_turn(&self.store.conn, &self.session, &job.role, Some(id))?.map(|_| "You were interrupted.".to_owned())
        };
        let text = noise::crew_note(&prompts::job_input(&self.def.roles[&job.role], &message, &job));
        Ok(Some(Todo { job: Some(id), text, info: json!({}), why, images: Vec::new() }))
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
        let item = todo.job.map_or(Item::Lead, Item::Job);
        let id = self.atomic(|this| {
            if let Some(job) = todo.job { db::set_job(&this.store.conn, &this.session, job, JobState::Runs)?; }
            this.save_flow()?;
            this.event(Entry::new(Kind::Turn, &todo.text).role(role).job(todo.job).with(info))
        })?;
        let seen = self.seen(item)?;
        self.live(role).turn = Some(Turn::new(id, item, todo, seen));
        if let Err(error) = self.send(role, id) {
            self.close(role)?;
            self.end_turn(role, End::Broken(format!("{error:#}")))?;
        }
        Ok(())
    }

    pub(super) fn seen(&self, item: Item) -> Result<Seen> {
        Ok(match item { Item::Job(id) => db::job(&self.store.conn, &self.session, id)?.seen, _ => Seen::default() })
    }

    fn send(&mut self, role: &str, id: i64) -> Result<()> {
        self.start_process(role, id)?;
        self.open_turn(role, id)?;
        let live = self.live(role);
        let (Some(process), Some(turn)) = (&mut live.process, &live.turn) else { bail!("the agent of {role} does not run") };
        let todo = &turn.todo;
        if let Some(command) = todo.info.get("command") {
            return process.driver.run_command(command["name"].as_str().unwrap_or_default(), command["args"].as_str().unwrap_or_default());
        }
        let text = match &todo.why {
            Some(why) => noise::crew_note(&format!("{why} Look at what is already done, then finish it. frag did not carry out the crew \
                tools you called in a turn that was interrupted. This is what you were given:\n\n{}", todo.text)),
            None => todo.text.clone(),
        };
        let preface = std::mem::take(&mut live.preface);
        let text = if preface.is_empty() { text } else { format!("{preface}\n\n{text}") };
        process.driver.send(TurnInput { text, images: todo.images.clone() })
    }

    /// Tells the agent more in the same turn.
    pub(super) fn send_more(&mut self, role: &str, id: i64, text: String) -> Result<()> {
        if self.live(role).restart {
            self.start_process(role, id)?;
            self.open_tools(role, id)?;
        }
        let live = self.live(role);
        let text = match std::mem::take(&mut live.preface) { preface if preface.is_empty() => text, preface => format!("{preface}\n\n{text}") };
        live.process.as_mut().context("the agent does not run")?.driver.send(text.into())
    }

    /// From now on changes count for this turn, and its tools work.
    pub(super) fn open_turn(&mut self, role: &str, id: i64) -> Result<()> {
        let known = self.left_out();
        self.record(|recorder| recorder.begin(id))?;
        self.tell_left_out(&known)?;
        self.open_tools(role, id)
    }

    fn open_tools(&mut self, role: &str, id: i64) -> Result<()> {
        let live = self.live(role);
        if live.turn.as_ref().is_some_and(|turn| turn.item == Some(Item::Own)) { return Ok(()); }
        let driver = live.process.as_ref().context("the agent does not run")?.id.clone();
        calls::begin_turn(&self.store, &Caller { session: self.session.clone(), role: role.into(), driver }, &id.to_string())
    }

    /// Starts the agent of a role, if it does not run, with the native session it had.
    fn start_process(&mut self, role: &str, turn: i64) -> Result<()> {
        if self.live(role).restart { self.close(role)?; }
        if self.live(role).process.is_some() { return Ok(()); }
        let (def, id) = (self.def.roles[role].clone(), uuid::Uuid::new_v4().to_string());
        let prompt = prompts::prompt(&self.def, role, &def);
        let start = |resume: Option<&str>| (self.start)(RoleStart { role, def: &def, mode: self.def.mode, cwd: self.recorder.cwd(), resume,
            prompt: &prompt, driver_id: &id, session: &self.session });
        let old = db::native(&self.store.conn, &self.session, role)?;
        let resumed = match old.as_deref().map(|old| start(Some(old))) {
            Some(Err(error)) => {
                let text = format!("{role} could not go on with its session, so it starts a new one: {error:#}");
                self.event(Entry::new(Kind::Notice, &text).role(role))?;
                None
            }
            started => started.transpose()?,
        };
        let is_new = resumed.is_none();
        let driver = match resumed { Some(driver) => driver, None => start(None)? };
        let native = driver.native_id().context("the agent gave no session id")?.to_owned();
        let preface = self.introduce(role, &native, is_new, turn)?;
        let live = self.live(role);
        live.process = Some(Process { driver, id });
        live.preface = preface;
        Ok(())
    }

    /// Notes the native session of a role and gives the text for its first message.
    fn introduce(&mut self, role: &str, native: &str, is_new: bool, turn: i64) -> Result<String> {
        let (conn, session, agent) = (&self.store.conn, &self.session, self.agent(role));
        let mut parts = Vec::new();
        if role == COORDINATOR {
            // The user's own session: it stands in the list, and what is in the session already goes on in it.
            let link = if is_new {
                let before: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM segments g JOIN crews c ON c.session_id=g.session_id
                    WHERE g.session_id=?1 AND COALESCE(g.started_at,g.last_activity_at,0)<c.created_at)", [session], |row| row.get(0))?;
                let link = open::link_native(&self.store, session, agent, native, false)?;
                before.then_some(link)
            } else if open::current(&self.paths, &self.store, session, agent)?.is_some_and(|known| known.native_id == native && known.news) {
                Some(open::link_native(&self.store, session, agent, native, true)?)
            } else {
                None
            };
            parts.extend(link.map(|link| open::link_line(&link)));
        } else {
            db::hide_native(conn, session, role, agent, native)?;
        }
        if is_new {
            db::set_native(conn, session, role, Some(native))?;
            let earlier: Vec<Event> = db::events(conn, session, 0)?.into_iter().filter(|event| event.id < turn).collect();
            parts.extend(transcript::seed(&earlier, role, &self.scrubber).map(|seed| noise::crew_note(&seed)));
        }
        Ok(parts.join("\n\n"))
    }

    /// Ends the process of a role, and with it what it left running.
    pub(super) fn close(&mut self, role: &str) -> Result<()> {
        let live = self.live(role);
        live.restart = false;
        live.events.clear();
        let tasks = std::mem::take(&mut live.tasks);
        if let Some(process) = live.process.take() && let Err(error) = process.driver.shutdown() {
            self.event(Entry::new(Kind::Error, &format!("{error:#}")).role(role))?;
        }
        tasks.into_iter().try_for_each(|task| self.task_ended(role, &task))
    }

    pub(super) fn end_turn(&mut self, role: &str, end: End) -> Result<()> {
        let Some(mut turn) = self.live(role).turn.take() else { return Ok(()) };
        let item = turn.item.unwrap_or(Item::Own);
        if item != Item::Own { calls::end_turn(&self.store, &self.session)?; }
        // A call of the crew's tools can still be on its way. It names only the process, so the next turn gets another one.
        if turn.cut || !turn.crew_calls.is_empty() || !matches!(end, End::Done) { self.live(role).restart = true; }
        let (mut files, mut refs, mut error) = (Vec::new(), Vec::new(), String::new());
        if self.recorder.open_turns().contains(&turn.id) {
            let (id, known) = (turn.id, self.left_out());
            match self.record(|recorder| recorder.end(id)) {
                Ok(changes) => (files, refs) = changes,
                Err(cause) => error = format!("frag could not record the changes: {cause:#}"),
            }
            self.tell_left_out(&known)?;
        }
        self.atomic(|this| {
            for open in std::mem::take(&mut turn.requests).into_values() { this.withdraw(&open)?; }
            if !files.is_empty() || !refs.is_empty() {
                let text = files.iter().map(|file| format!("{} {} +{} -{}", file.status, file.path.display(), file.added, file.removed))
                    .chain(refs.iter().map(|moved| format!("moved {}", moved.name))).collect::<Vec<_>>().join("\n");
                this.event(Entry::new(Kind::Changes, &text).role(role).job(turn.todo.job).parent(turn.id).with(json!({"files": files, "refs": refs})))?;
            }
            if !error.is_empty() { this.event(Entry::new(Kind::Error, &error).role(role).job(turn.todo.job).parent(turn.id))?; }
            db::add_tokens(&this.store.conn, &this.session, role, turn.tokens)?;
            this.event(Entry::new(Kind::TurnEnd, "").role(role).job(turn.todo.job).parent(turn.id).with(json!({"tokens": turn.tokens})))?;

            if this.def.roles.get(role).is_some_and(|role| role.access == Access::Tests) {
                for file in files.iter().filter(|file| file.named) {
                    let test = file.path.strip_prefix(this.recorder.project()).is_ok_and(policy::test_file);
                    if !test && !turn.seen.facts.no_tests.contains(&file.path) { turn.seen.facts.no_tests.push(file.path.clone()); }
                }
            }
            turn.seen.facts.changes(files, refs);
            // Also what the job changed before a pause.
            let changed = turn.seen.facts.changed.iter().any(|file| file.named);
            turn.seen.facts.background = this.live(role).tasks.iter().map(|task| task.title.clone()).collect();
            match item {
                Item::Own => this.say(role, &turn, if role == COORDINATOR { Kind::Answer } else { Kind::Said })?,
                Item::Lead => this.end_lead(turn, end)?,
                Item::Job(id) => this.end_job_turn(role, id, turn, end, changed)?,
            }
            this.save_flow()
        })
    }

    /// Writes down the last message of a turn.
    fn say(&self, role: &str, turn: &Turn, kind: Kind) -> Result<()> {
        let text = turn.last_words();
        if text.trim().is_empty() { return Ok(()); }
        let open = match kind {
            Kind::Answer => {
                let report = Report { status: Outcome::Done, ..Report::from_last_message("") };
                JobResult { role: role.into(), report, facts: turn.seen.facts.clone(), tokens: turn.tokens }.open_items()
            }
            _ => Vec::new(),
        };
        self.event(Entry::new(kind, &text).role(role).job(turn.todo.job).parent(turn.id).with(json!({"open": open})))?;
        Ok(())
    }

    fn end_lead(&mut self, mut turn: Turn, end: End) -> Result<()> {
        let stopped = self.flow.stopped();
        let later = match (&end, turn.limit) {
            _ if stopped => None,
            (End::Later(why), _) => Some(why.clone()),
            (_, Some(resets_at)) => {
                self.limit(COORDINATOR, resets_at)?;
                Some("The quota was used up.".into())
            }
            _ => None,
        };
        if let Some(why) = later {
            self.say(COORDINATOR, &turn, Kind::Said)?;
            turn.todo.why = Some(why);
            self.todo = Some(turn.todo);
            return Ok(());
        }
        let mut kind = if stopped { Kind::Said } else { Kind::Answer };
        if let End::Broken(reason) = &end {
            kind = Kind::Said;
            self.event(Entry::new(Kind::Error, &format!("The Coordinator broke off: {reason}")).role(COORDINATOR).parent(turn.id))?;
            self.flow.apply(Input::Notice(format!("Your last turn broke off: {}", report::clip(reason, WAITING))))?;
        } else if !stopped {
            for (_, call) in calls::of_turn(&self.store.conn, &self.session, &turn.id.to_string())? {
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
                    Call::Report(_) | Call::Diff { .. } => continue,
                }
                // The answer comes with the results, or after the user's.
                kind = Kind::Said;
            }
        }
        self.live(COORDINATOR).hits = 0;
        if kind != Kind::Answer || turn.last_words() != turn.failure {
            self.say(COORDINATOR, &turn, kind)?;
        } else if turn.failure.is_empty() {
            self.event(Entry::new(Kind::Notice, "The Coordinator ended without an answer.").parent(turn.id))?;
        }
        self.flow.apply(Input::CoordinatorDone)?;
        Ok(())
    }

    pub(super) fn drop_job(&mut self, id: JobId) -> Result<()> { db::set_job(&self.store.conn, &self.session, id, JobState::Stopped) }

    fn end_job_turn(&mut self, role: &str, id: JobId, mut turn: Turn, end: End, changed: bool) -> Result<()> {
        turn.seen.tokens += turn.tokens;
        db::set_seen(&self.store.conn, &self.session, id, &turn.seen)?;
        let calls = calls::of_turn(&self.store.conn, &self.session, &turn.id.to_string())?;
        let reported = calls.iter().any(|(_, call)| matches!(call, Call::Report(_)));
        if self.flow.stopped() {
            self.say(role, &turn, Kind::Said)?;
            self.drop_job(id)?;
            self.flow.apply(Input::JobDone { job: id, changed: false, finished: false, waits_for: Vec::new() })?;
            return Ok(());
        }
        let mut report = calls::report(&calls, &turn.last_words());
        if reported { self.say(role, &turn, Kind::Said)?; }
        match end {
            End::Later(why) => {
                turn.todo.why = Some(why);
                self.todo = Some(turn.todo);
                return Ok(());
            }
            End::Broken(why) if !reported => report.why = why,
            _ if turn.limit.is_some() && !reported => {
                self.limit(role, turn.limit.flatten())?;
                return self.job_waits(id, vec![quota_name(id)], changed);
            }
            _ if !reported && report.why.is_empty() => report.why = turn.failure.clone(),
            _ => {}
        }
        self.live(role).hits = 0;
        let live = self.live(role);
        let waits = report.waits_for.iter().filter(|task| turn.ended_tasks.contains(*task) || live.tasks.iter().any(|known| known.id == **task))
            .map(|task| task_name(role, task)).collect();
        self.end_job(id, report, waits, changed)
    }

    pub(super) fn job_waits(&mut self, id: JobId, waits_for: Vec<String>, changed: bool) -> Result<()> {
        db::set_job(&self.store.conn, &self.session, id, JobState::Waits)?;
        self.flow.apply(Input::JobDone { job: id, changed, finished: false, waits_for })?;
        self.save_flow()
    }

    /// Ends a job with its report, unless it waits for background tasks.
    fn end_job(&mut self, id: JobId, report: Report, waits_for: Vec<String>, changed: bool) -> Result<()> {
        if !waits_for.is_empty() { return self.job_waits(id, waits_for, changed); }
        db::set_report(&self.store.conn, &self.session, id, &report)?;
        db::set_job(&self.store.conn, &self.session, id, report.status.into())?;
        let result = db::job(&self.store.conn, &self.session, id)?.result().context("a job without a result")?;
        let open = result.open_items();
        self.event(Entry::new(Kind::Result, &report.did).role(&result.role).job(Some(id)).with(json!({"status": report.status, "open": open})))?;
        self.flow.apply(Input::JobDone { job: id, changed, finished: result.finished(), waits_for })?;
        self.save_flow()
    }
}
