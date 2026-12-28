//! What the user tells the crew, from the inbox.

use super::events::STOP_LIMIT;
use super::turns::End;
use super::*;
use crate::crew::commands::FOR_EVERY_AGENT;
use crate::crew::db::{Card, Command};
use crate::crew::def::{CrewDef, Mode, RoleDef, valid_name};
use crate::crew::driver::Applied;
use crate::crew::flow::Input;
use crate::crew::images;
use crate::crew::report::{clip, flat};
use crate::crew::view::TURNED;
use anyhow::{Context, anyhow};
use serde_json::json;
use std::time::Instant;

/// How often the agents are heard at most before their session turns.
const LISTENS: usize = 1_000;

/// Characters of a new session's title, until its agent gives it one.
const TITLE: usize = 80;

impl Runner {
    /// Takes the user's commands. One that does not fit is refused and changes nothing.
    pub(super) fn obey(&mut self) -> Result<bool> {
        let mut moved = false;
        while let Some((id, command)) = db::take(&self.store.conn, &self.session)? {
            // The agent may have taken back what the user answers, ended what he stops, or begun a turn by itself. It is not
            // read within the transaction.
            if matches!(command, Command::Decide { .. } | Command::StopTask { .. } | Command::StopWithTasks { .. } | Command::Finish
                | Command::RunCommand { .. } | Command::MakeRoom { .. } | Command::SetRole { .. } | Command::Wake) {
                read_ahead(&mut self.roles);
            }
            // Its processes end with the change, so all they have said has to be heard first.
            if matches!(command, Command::Become { .. }) {
                // An agent at rest comes to its end. One that does not works, and then nothing changes.
                for _ in 0..LISTENS { if !self.listen()? { break; } }
                read_ahead(&mut self.roles);
            }
            // Taken stays taken when the rest is not written: nobody does a command twice.
            self.atomic(|this| {
                this.command = Some(id);
                let outcome = this.whole(|this| this.apply(command))?;
                let ended = this.command.take().is_some();
                // An answer to an agent ends when the agent has it.
                if outcome.is_ok() && !ended { return Ok(()); }
                db::finish(&this.store.conn, id, &outcome)
            })?;
            moved = true;
        }
        Ok(moved)
    }

    /// Does all of it or nothing. The inner result is why nothing was done.
    pub(super) fn whole(&mut self, work: impl FnOnce(&mut Self) -> Result<()>) -> Result<Result<()>> {
        self.store.conn.execute_batch("SAVEPOINT command")?;
        let before = (self.def.clone(), self.flow.clone(), self.runtime.clone(), self.halted);
        let effects = self.effects.len();
        let outcome = work(self);
        if let Err(error) = &outcome {
            if is_lost(error) { return outcome.map(Ok); }
            self.store.conn.execute_batch("ROLLBACK TO command")?;
            (self.def, self.flow, self.runtime, self.halted) = before;
            self.effects.truncate(effects);
        }
        self.store.conn.execute_batch("RELEASE command")?;
        Ok(outcome)
    }

    /// Nobody waits for the outcome of what came at its time.
    pub(super) fn not_done(&self, why: &anyhow::Error) -> Result<()> { self.event(Entry::new(Kind::Error, &format!("What was due now was not done: {why:#}"))).map(drop) }

    fn apply(&mut self, command: Command) -> Result<()> {
        self.carry_out(command, None)
    }

    /// `rhythm`: it is no command of the user now, but one that comes at its time.
    pub(super) fn carry_out(&mut self, command: Command, rhythm: Option<&str>) -> Result<()> {
        let says = |this: &mut Self, text: &str, mut info: serde_json::Value| match rhythm {
            Some(rhythm) => { info["comes"] = json!(rhythm); this.message(text, info) }
            None => this.arrives(text, info),
        };
        match command {
            Command::Message(text) => {
                ensure!(!text.trim().is_empty(), "the message is empty");
                ensure!(images::message_bytes(&text, &[]) <= images::MESSAGE_BYTES, "message too large for the agent. Send it in parts.");
                says(self, &text, json!({"images": []}))
            }
            Command::Images { text, images: files, numbers } => {
                ensure!(!files.is_empty(), "no images");
                let info = self.keep_images(&text, &files, &numbers)?;
                says(self, &text, info)
            }
            Command::Next { text, images: files, numbers } => {
                ensure!(!text.trim().is_empty() || !files.is_empty(), "what is to come next? /next TEXT");
                let info = self.keep_images(&text, &files, &numbers)?;
                self.comes_next(&text, info)
            }
            Command::Queue(change) => self.change_queue(change),
            Command::Stop => {
                self.stop()?;
                self.after_commit(Self::interrupt)
            }
            Command::StopWithTasks { stop_tasks } => {
                let tasks = self.running_tasks();
                if !tasks.is_empty() && stop_tasks.is_none() {
                    anyhow::bail!("running tasks: {}. Choose --stop-tasks or --leave-tasks", self.task_names(&tasks));
                }
                let (of_agy, others): (Vec<_>, Vec<_>) = tasks.into_iter().partition(|(role, ..)| self.agent(role) == AgentKind::Agy);
                ensure!(stop_tasks != Some(false) || of_agy.is_empty(),
                    "Antigravity cannot leave its running commands: {}. Choose --stop-tasks", self.task_names(&of_agy));
                self.stop()?;
                if stop_tasks != Some(true) || others.is_empty() { return self.after_commit(Self::interrupt); }
                // Interrupting the Agy turn stops its commands. The others are known to be stopped when their agents say so.
                let command = self.command.take();
                self.after_commit(move |this| {
                    let mut left = this.stop_tasks(&others, Instant::now() + STOP_LIMIT);
                    this.interrupt()?;
                    // A task of Copilot ends only with its process, which begins again with the next message.
                    for role in left.iter().map(|((role, ..), _)| role.clone()).filter(|role| this.agent(role) == AgentKind::Copilot).collect::<BTreeSet<_>>() {
                        this.close(&role)?;
                        // Nobody is left who could tell that the turn has ended.
                        this.end_turn(&role, End::Interrupted)?;
                        left.retain(|((of, ..), _)| *of != role);
                    }
                    this.end_command(command, if left.is_empty() { Ok(()) } else {
                        Err(anyhow!("the {} stopped, but not these background tasks: {}", this.def.whole(), this.still_run(&left)))
                    })
                })
            }
            Command::Pause(true) => {
                ensure!(self.halted.is_none(), "the {} does not run", self.def.whole());
                self.pause()
            }
            Command::Pause(false) => {
                ensure!(self.halted == Some(State::Paused), "the {} is not paused", self.def.whole());
                self.halted = None;
                Ok(())
            }
            Command::Mode(mode) => self.set_mode(mode),
            Command::Decide { request, decision, scope } => self.answer(request, decision, scope),
            // The Coordinator's own items.
            Command::Dismiss(0) => {
                self.runtime.coordinator = db::Seen::default();
                if let Some(turn) = &mut self.live(COORDINATOR).turn { turn.seen = db::Seen::default(); }
                Ok(())
            }
            Command::Dismiss(job) => {
                let seen = db::dismiss(&self.store.conn, &self.session, job)?;
                for turn in self.roles.values_mut().filter_map(|live| live.turn.as_mut()).filter(|turn| turn.todo.job == Some(job)) {
                    turn.seen = seen.clone();
                }
                Ok(())
            }
            Command::RunCommand { name, args, typed } => {
                let name = name.trim_start_matches('/');
                ensure!(!name.is_empty() && !name.chars().any(char::is_whitespace), "invalid skill or command name");
                self.can_run_command()?;
                let typed = typed.filter(|text| !text.trim().is_empty())
                    .unwrap_or_else(|| if args.is_empty() { format!("/{name}") } else { format!("/{name} {args}") });
                let (name, command) = (name.to_owned(), self.command.take());
                let due = rhythm.is_some();
                self.after_commit(move |this| this.run_command(command, &name, &args, &typed, due))
            }
            Command::Wake => {
                let command = self.command.take();
                self.after_commit(move |this| {
                    let woken = this.wake();
                    if woken.as_ref().is_err_and(is_lost) { return woken; }
                    this.end_command(command, woken)
                })
            }
            Command::MakeRoom { role } => self.make_room(&role),
            Command::MakeRoomAll => self.make_room_everywhere(),
            Command::Goal(text) => self.set_goal(text.as_deref()),
            Command::Later(timer) => self.add_timer(*timer),
            Command::DropLater { made } => self.drop_timer(made),
            Command::StopTask { role, task } => self.stop_task(&role, &task),
            Command::SetRole { name, role } => self.set_role(&name, role),
            Command::Become { name, def } => self.turn_into(&name, *def),
            Command::Finish => {
                let tasks = self.running_tasks();
                ensure!(tasks.is_empty(), "running tasks: {}. Stop them before ending the {}", self.task_names(&tasks), self.def.whole());
                self.runtime.timers.clear();
                self.stop()?;
                self.halted = Some(State::Done);
                // What the user allowed ends with it.
                self.runtime.grants.clear();
                self.after_commit(|this| {
                    let ended = format!("the {} has ended", this.def.whole());
                    this.close_all(|| End::Broken(ended.clone()))?;
                    this.roles.clear();
                    Ok(())
                })
            }
        }
    }

    /// What the event of a message has to have of its images.
    fn keep_images(&self, text: &str, files: &[PathBuf], numbers: &[usize]) -> Result<serde_json::Value> {
        ensure!(files.len() <= images::MAX_IMAGES, "a message has at most {} images", images::MAX_IMAGES);
        ensure!(images::message_bytes(text, files) <= images::MESSAGE_BYTES, "message too large for the agent. Send text and images separately.");
        let copies = files.iter().map(|file| images::keep(&self.paths, &self.session, file)).collect::<Result<Vec<_>>>()?;
        Ok(json!({"images": copies, "numbers": numbers}))
    }

    /// A slash command is a turn of its own. Unlike a message it does not wait.
    fn can_run_command(&self) -> Result<()> {
        let (whole, lead) = (self.def.whole(), self.def.lead());
        let rests = format!("a command needs a {whole} that rests");
        if let Some((role, _)) = self.roles.iter().find(|(_, live)| live.turn.is_some()) { bail!("{} works; {rests}", self.def.called(role)); }
        self.nobody_begins()?;
        ensure!(!self.is_limited(COORDINATOR, self.agent_for(COORDINATOR, None)), "the quota of {lead} is used up; a command would have to wait for it");
        let now = if self.halted == Some(State::Paused) { "was paused in its work" } else { "works" };
        ensure!(self.flow.running().is_none() && self.runtime.todo.is_none() && !self.flow.goes_on(), "the {whole} {now}; {rests}");
        ensure!(self.flow.waits().is_empty(), "a job waits for a background task or a quota; {rests}");
        let tasks: Vec<_> = self.running_tasks().into_iter().filter(|(role, ..)| role == COORDINATOR).collect();
        ensure!(tasks.is_empty() || !self.roles.get(COORDINATOR).is_some_and(|live| live.restart),
            "{lead} has to start again, and that would end its background tasks: {}. Stop them first", self.task_names(&tasks));
        Ok(())
    }

    /// Starts the Coordinator's agent, unless it runs or has to wait. It gets no message, so this costs no quota.
    fn wake(&mut self) -> Result<()> {
        if self.live(COORDINATOR).process.is_some() || self.can_run_command().is_err() { return Ok(()); }
        self.start_process(COORDINATOR, i64::MAX)
    }

    /// Whether a role has a session with something in it.
    pub(super) fn has_worked(&self, role: &str) -> Result<bool> {
        let unused = self.roles.get(role).and_then(|live| live.process.as_ref()).is_some_and(|process| process.unused);
        Ok(!unused && db::native(&self.store.conn, &self.session, role)?.is_some())
    }

    /// Lets the agent of a role sum up the session it has. The others may work meanwhile.
    pub(super) fn make_room(&mut self, role: &str) -> Result<()> {
        let role = self.def.place(role).to_owned();
        let role = role.as_str();
        if !self.def.roles.contains_key(role) {
            if self.def.solo { bail!("{} is not here: there is {}", self.def.title(role), self.def.roles.keys().map(|role| self.def.title(role)).collect::<Vec<_>>().join(", ")); }
            bail!("no role '{role}': this crew has {}", self.def.roles.keys().map(String::as_str).collect::<Vec<_>>().join(", "));
        }
        let (agent, name, whole) = (self.def.roles[role].agent, self.def.title(role), self.def.whole());
        ensure!(self.halted != Some(State::Paused), "the {whole} is paused; let it go on first");
        ensure!(self.halted.is_none(), "the {whole} has ended");
        let live = self.live(role);
        ensure!(live.turn.is_none() && !live.speaks_first(), "{name} works; it can make room once it rests");
        // Its process cannot stay: it has to start again, or it is that of another agent for one job.
        let ends = live.restart || live.process.as_ref().is_some_and(|process| process.alternate_job.is_some());
        ensure!(!ends || live.tasks.is_empty(), "{name} has to start again, and that would end its background tasks. Stop them or wait");
        ensure!(!self.is_limited(role, agent), "the quota of {name} is used up");
        ensure!(self.has_worked(role)?, "{name} has not worked yet, so its context is empty");
        // A start can take half a minute, in which nobody would answer the requests of those who work.
        if ends || self.live(role).process.is_none() {
            let other = self.roles.iter().find(|(_, live)| live.turn.is_some() || live.speaks_first()).map(|(other, _)| self.def.title(other));
            if let Some(other) = other { bail!("{other} works, and the agent of {name} has to start first; it can make room once the {whole} rests"); }
        }
        self.begin(role, Todo::room())
    }

    /// An agent can begin a turn by itself at any time, and frag has not looked at it yet.
    fn nobody_begins(&self) -> Result<()> {
        let Some((role, _)) = self.roles.iter().find(|(_, live)| live.begins()) else { return Ok(()) };
        let who = if role == COORDINATOR { self.def.lead() } else { self.def.called(role) };
        bail!("{who} is working; a command needs a {} that rests", self.def.whole())
    }

    /// Only the agent knows its commands. What the user named with `@` stands behind the arguments: the command has to come first.
    /// Nothing is written before it has taken this one, and a refusal ends nothing.
    fn run_command(&mut self, command: Option<i64>, name: &str, args: &str, typed: &str, due: bool) -> Result<()> {
        // None: a command for every agent that this one does not have, or not now.
        let found = self.start_process(COORDINATOR, i64::MAX).and_then(|()| {
            let driver = &mut self.live(COORDINATOR).process.as_mut().context("the agent does not run")?.driver;
            // Claude has it under another name.
            let own = if name == "review" && driver.check_command(name).is_err() { "code-review" } else { name };
            let own = match driver.check_command(own) {
                Ok(()) => Some(own),
                Err(error) if is_lost(&error) || !FOR_EVERY_AGENT.contains(&name) => return Err(error),
                Err(_) => None,
            };
            self.live(COORDINATOR).read_all();
            self.nobody_begins().map(|()| own)
        });
        let (taken, own) = match found { Ok(own) => (Ok(()), own), Err(error) => (Err(error), None) };
        if taken.as_ref().is_err_and(is_lost) { return taken; }
        self.atomic(|this| {
            if let (Err(error), true) = (&taken, due) { this.not_done(error)?; }
            if taken.is_ok() && !due { this.renew_goal(); }
            if taken.is_ok() && own.is_none() {
                this.message(typed, json!({"images": [], "asks": name}))?;
            } else if let Some(name) = own {
                this.flow.apply(Input::Woke(None))?;
                let user_id = this.event(Entry::new(Kind::User, typed).with(json!({"images": []})))?;
                this.goes_on_with(typed)?;
                let named = this.named(this.agent(COORDINATOR), args);
                let args = named.map_or_else(|| args.to_owned(), |named| format!("{args}\n\n{}", crate::noise::crew_note(&named)));
                this.begin(COORDINATOR, Todo::command(name, &args, typed, user_id))?;
            }
            command.map_or(Ok(()), |command| db::finish(&this.store.conn, command, &taken))
        })
    }

    pub(super) fn message(&mut self, text: &str, images: serde_json::Value) -> Result<()> {
        // Asked first: with the message in the log, no question is open any more.
        if !self.is_at_work()? { self.runtime.queue.work += 1; }
        self.event(Entry::new(Kind::User, text).with(images))?;
        if self.halted == Some(State::Paused) || self.runtime.todo.as_ref().is_some_and(|todo| todo.job.is_some()) {
            self.set_aside()?;
        }
        self.flow.apply(Input::User(text.into()))?;
        self.goes_on_with(text)
    }

    /// What the user writes opens a paused or finished crew again.
    fn goes_on_with(&mut self, text: &str) -> Result<()> {
        self.halted = None;
        for (id, _, card) in db::cards(&self.store.conn, &self.session)? {
            if matches!(card, Card::Rounds | Card::Goal { .. }) { self.settle(id, None, "withdrawn")?; }
        }
        if self.store.session(&self.session)?.title == PLACEHOLDER_TITLE { self.store.sync_title(&self.session, &clip(&flat(text), TITLE))?; }
        self.store.touch_session(&self.session)
    }

    fn set_mode(&mut self, mode: Mode) -> Result<()> {
        // What the user allowed was meant for a mode that lets through more.
        if mode.freedom() < self.def.mode.freedom() {
            self.runtime.grants.clear();
            self.count_yes_once();
        }
        self.def.mode = mode;
        // Codex can go on as soon as its last permission is closed, so it gets the mode first. The others first lose
        // what they may not do any more: Claude can fetch a yes while it takes the mode, and Agy's process can end with it.
        self.after_commit(move |this| this.apply_mode(mode, true))?;
        self.withdraw_forbidden_permissions()?;
        self.after_commit(move |this| this.apply_mode(mode, false))
    }

    /// Gives the mode to the running agents: to Codex, or to all others.
    fn apply_mode(&mut self, mode: Mode, codex: bool) -> Result<()> {
        let (mut later, mut cut) = (Vec::new(), Vec::new());
        for (role, live) in &mut self.roles {
            let Some(process) = live.process.as_mut().filter(|process| (process.agent == AgentKind::Codex) == codex) else { continue };
            // A process that does not take the mode has to start with it.
            let applied = process.driver.set_mode(mode).unwrap_or(Applied::Restart);
            live.restart |= applied == Applied::Restart;
            if applied == Applied::Cut { cut.push(role.clone()); } else if applied != Applied::Now && live.turn.is_some() { later.push(role.clone()); }
        }
        if !later.is_empty() {
            let text = format!("{} keeps the old limits of its process until its next turn. frag asks by the new mode already.",
                later.iter().map(|role| self.def.called_first(role)).collect::<Vec<_>>().join(", "));
            self.event(Entry::new(Kind::Notice, &text))?;
        }
        for role in cut {
            self.event(Entry::new(Kind::Notice, &format!("{} did not take the new mode, so frag ended its process. Its work goes on in a new one.", self.def.called_first(&role))).role(&role))?;
            self.close(&role)?;
            self.end_turn(&role, End::Later("The mode changed.".into()))?;
        }
        Ok(())
    }

    /// Changes a role, or turns it off without a definition. One that works changes once it has ended its work.
    fn set_role(&mut self, name: &str, role: Option<RoleDef>) -> Result<()> {
        if self.def.solo { return self.set_solo(name, role.context("the agents of Solo are turned off in Settings, Config")?); }
        ensure!(valid_name(name), "'{name}' is no name for a role");
        ensure!(role.is_some() || self.def.roles.contains_key(name), "no role '{name}'");
        // The crew has to be whole also after what still waits.
        let mut def = self.def.clone();
        let wanted = (name.to_owned(), role.clone());
        for (name, role) in self.runtime.next_roles.clone().into_iter().chain([wanted]) {
            match role { Some(role) => def.roles.insert(name, role), None => def.roles.remove(&name) };
        }
        def.validate()?;
        if self.def.roles.get(name) == role.as_ref() {
            self.runtime.next_roles.remove(name);
            self.runtime.off_roles.remove(name);
            return Ok(());
        }
        // Turned on again it is what the user wanted last, also when it never was that.
        match (&role, self.runtime.next_roles.get(name)) {
            (None, Some(Some(wanted))) => _ = self.runtime.off_roles.insert(name.into(), wanted.clone()),
            (Some(_), _) => _ = self.runtime.off_roles.remove(name),
            _ => {}
        }
        if !self.is_busy(name, role.is_none()) { return self.change_role(name, role); }
        self.runtime.next_roles.insert(name.into(), role);
        self.waits_for_tasks(name)
    }

    fn waits_for_tasks(&self, name: &str) -> Result<()> {
        let tasks: Vec<_> = self.running_tasks().into_iter().filter(|task| task.0 == name).collect();
        if !tasks.is_empty() {
            let text = format!("{} changes once its background tasks have ended: {}. Stop them or wait.", self.def.called_first(name), self.task_names(&tasks));
            self.event(Entry::new(Kind::Notice, &text).role(name))?;
        }
        Ok(())
    }

    /// Changes an agent of Solo. Another one in the first place changes places with the one that was there, so more than one can
    /// change: while one of them works, all wait.
    fn set_solo(&mut self, name: &str, role: RoleDef) -> Result<()> {
        let mut def = self.def.clone();
        // What still waits was wanted before.
        for (name, role) in self.runtime.next_roles.clone() {
            match role { Some(role) => def.roles.insert(name, role), None => def.roles.remove(&name) };
        }
        ensure!(def.roles.contains_key(name), "{} is not here", self.def.title(name));
        let def = def.solo_with(name, role);
        def.validate()?;
        let names: BTreeSet<&String> = self.def.roles.keys().chain(def.roles.keys()).collect();
        self.runtime.next_roles = names.into_iter().map(|name| (name.clone(), def.roles.get(name).cloned()))
            .filter(|(name, role)| self.def.roles.get(name) != role.as_ref()).collect();
        let changes = self.runtime.next_roles.clone();
        if changes.iter().any(|(name, role)| self.is_busy(name, role.is_none())) {
            return changes.keys().try_for_each(|name| self.waits_for_tasks(name));
        }
        while let Some((name, role)) = self.next_role() { self.change_role(&name, role)?; }
        Ok(())
    }

    /// The next role to change that has nothing to do. In Solo the first agent comes before those that help: when it cannot
    /// change, no two end as one. One that is there no more goes last, so that there is always one that helps.
    fn next_role(&self) -> Option<(String, Option<RoleDef>)> {
        let next = &self.runtime.next_roles;
        // Those that change places do it together.
        let swaps = self.def.solo && next.get(COORDINATOR).is_some_and(|role| role.as_ref().is_some_and(|role| role.agent != self.def.roles[COORDINATOR].agent));
        if swaps && next.iter().any(|(name, role)| self.is_busy(name, role.is_none())) { return None; }
        let first = |name: &str, role: &Option<RoleDef>| !self.def.solo || name == COORDINATOR
            || !next.contains_key(COORDINATOR) && (role.is_some() || next.values().all(Option::is_none));
        next.iter().find(|(name, role)| first(name, role) && !self.is_busy(name, role.is_none())).map(|(name, role)| (name.clone(), role.clone()))
    }

    /// Whether a change would end what the role does. One to be turned off also gets its turn for the task its job waited for.
    fn is_busy(&self, name: &str, off: bool) -> bool {
        self.roles.get(name).is_some_and(|live| live.turn.is_some() || !live.tasks.is_empty() || live.speaks_first())
            || self.flow.ready().is_some_and(|id| self.flow.job(id).is_some_and(|job| job.role == name)
                && (self.begins_itself(id) || off && !self.is_limited(name, self.agent_for(name, Some(id)))))
    }

    /// Changes a role that has ended its work since the user asked for it, in Solo all that can change.
    pub(super) fn change_roles(&mut self) -> Result<bool> {
        let Some((name, role)) = self.next_role() else { return Ok(false) };
        self.change_waiting(name, role)?;
        while self.def.solo && let Some((name, role)) = self.next_role() { self.change_waiting(name, role)?; }
        Ok(true)
    }

    fn change_waiting(&mut self, name: String, role: Option<RoleDef>) -> Result<()> {
        if let Err(error) = self.change_role(&name, role) {
            if is_lost(&error) { return Err(error); }
            self.runtime.next_roles.remove(&name);
            if self.def.solo && name == COORDINATOR {
                // Nobody changes places. Another model for one that helps still counts.
                let here = &self.def.roles;
                self.runtime.next_roles.retain(|name, role| role.is_some() && here.contains_key(name));
            }
            self.event(Entry::new(Kind::Error, &format!("{} stays as it is: {error:#}", self.def.called_first(&name))).role(&name))?;
        }
        Ok(())
    }

    /// The helpers of Solo are the agents that are turned on now: since the session last ran others may have come or gone.
    pub(super) fn take_helpers(&mut self, cfg: &Config) -> Result<()> {
        // A table that cannot be read changes nothing. Settings say what is wrong with it.
        let Some(now) = CrewDef::solo(cfg).ok().filter(|_| self.def.solo) else { return Ok(()) };
        let now = now.led_by(self.def.roles[COORDINATOR].agent);
        // The one that leads by the settings may be turned off by now, and none that is helps.
        let now: BTreeMap<&String, &RoleDef> = now.helpers().filter(|(name, _)| cfg.enabled_agents().iter().any(|agent| agent.as_str() == *name)).collect();
        if now.is_empty() { return Ok(()); }
        self.runtime.next_roles.retain(|name, role| name == COORDINATOR || role.as_ref().is_none_or(|role| cfg.agent_enabled(role.agent)));
        // Whoever made the session has just chosen them, and left out an agent nobody is signed in to: one that is still here is enough.
        let chosen = db::events(&self.store.conn, &self.session, 0)?.is_empty() && now.keys().any(|name| self.def.roles.contains_key(*name));
        if !chosen { for (name, role) in &now { if !self.def.roles.contains_key(*name) { self.change_role(name, Some((*role).clone()))?; } } }
        let gone: Vec<String> = self.def.roles.keys().filter(|name| *name != COORDINATOR && !now.contains_key(name)).cloned().collect();
        gone.iter().try_for_each(|name| self.change_role(name, None))
    }

    fn change_role(&mut self, name: &str, role: Option<RoleDef>) -> Result<()> {
        let mut def = self.def.clone();
        let old = match &role {
            Some(role) => def.roles.insert(name.into(), role.clone()),
            None => Some(def.roles.remove(name).with_context(|| format!("no role '{name}'"))?),
        };
        def.validate()?;
        let other_agent = old.as_ref().zip(role.as_ref()).is_some_and(|(old, new)| old.agent != new.agent);
        let other_access = old.as_ref().zip(role.as_ref()).is_some_and(|(old, new)| old.access != new.access);
        let other_model = old.as_ref().zip(role.as_ref()).is_some_and(|(old, new)| old.model != new.model);
        if other_agent && name == COORDINATOR { self.locks[1] = ActiveSessionLock::try_acquire_agent(&self.paths, &self.session, def.roles[name].agent)?; }
        self.close(name)?;
        if role.is_none() { self.hand_back(name)?; }
        self.runtime.next_roles.remove(name);
        match (&role, &old) {
            (None, Some(old)) if !self.def.solo => _ = self.runtime.off_roles.entry(name.into()).or_insert_with(|| old.clone()),
            _ => _ = self.runtime.off_roles.remove(name),
        }
        self.def = def;
        self.flow.set_after_changes(after_changes(&self.def));
        // The Coordinator's first text lists the roles.
        self.live(COORDINATOR).restart = true;
        // Another agent has not seen what the user allowed, nor the session.
        if other_agent || role.is_none() {
            db::set_native(&self.store.conn, &self.session, name, None)?;
            self.runtime.contexts.remove(name);
        }
        // Another model has another size, and only its agent knows it.
        if other_model && let Some(context) = self.runtime.contexts.get_mut(name) { context.size = None; }
        if other_agent || role.is_none() || other_access { self.runtime.grants.remove(name); }
        if other_agent || other_model {
            let jobs: Vec<JobId> = self.flow.open().filter(|(_, job)| job.role == name).map(|(id, _)| id).collect();
            for job in jobs { self.end_choice(job)?; }
            self.live(name).hits.clear();
            self.lift_all(name)?;
        }
        if !other_agent || name != COORDINATOR { return Ok(()); }
        // Its commands are other ones, which it tells once it runs.
        self.after_commit(|this| match this.wake() {
            Err(error) if !is_lost(&error) => this.atomic(|this| {
                let who = if this.def.solo { this.def.lead() } else { "the new agent of the Coordinator".into() };
                this.event(Entry::new(Kind::Error, &format!("{who} did not start: {error:#}")).role(COORDINATOR)).map(drop)
            }),
            woken => woken,
        })
    }

    /// Makes Solo of a crew or a crew of Solo. The one the user talks to goes on with its session, the others begin anew.
    fn turn_into(&mut self, name: &str, def: CrewDef) -> Result<()> {
        def.validate()?;
        // Another window can have done it already.
        ensure!(def.solo != self.def.solo, "the session goes on {} already", if def.solo { "in Solo" } else { "as a crew" });
        ensure!(def.solo || crate::config::crews_on(&self.paths)?, crate::config::CREWS_OFF);
        ensure!(self.halted != Some(State::Paused), "the {} is paused; let it go on first", self.def.whole());
        self.can_run_command()?;
        // Also a message that came just before and a task that is next in the queue are work.
        ensure!(!matches!(self.state()?, State::Works | State::Waits), "the {} works; let it finish first", self.def.whole());
        ensure!(self.flow.open().next().is_none(), "a job still waits; let it end or stop it first");
        let tasks = self.running_tasks();
        ensure!(tasks.is_empty(), "running tasks: {}. Stop them first", self.task_names(&tasks));
        let (old, new) = (self.def.roles[COORDINATOR].clone(), def.roles[COORDINATOR].clone());
        if old.agent != new.agent { self.locks[1] = ActiveSessionLock::try_acquire_agent(&self.paths, &self.session, new.agent)?; }
        let roles: BTreeSet<String> = self.def.roles.keys().chain(self.roles.keys()).chain(def.roles.keys()).cloned().collect();
        for role in &roles {
            self.close(role)?;
            self.lift_all(role)?;
            if role != COORDINATOR || old.agent != new.agent {
                db::set_native(&self.store.conn, &self.session, role, None)?;
                self.runtime.contexts.remove(role);
            }
        }
        if old.model != new.model && let Some(context) = self.runtime.contexts.get_mut(COORDINATOR) { context.size = None; }
        // Not before their processes have ended.
        self.after_commit(|this| {
            this.roles.retain(|role, _| role == COORDINATOR);
            Ok(())
        })?;
        self.live(COORDINATOR).hits.clear();
        self.runtime.grants.clear();
        self.runtime.next_roles.clear();
        self.runtime.off_roles.clear();
        let was = std::mem::replace(&mut self.def, def);
        self.flow.set_after_changes(after_changes(&self.def));
        db::set_name(&self.store.conn, &self.session, name)?;
        let text = if self.def.solo {
            let helpers: Vec<String> = self.def.helpers().map(|(name, _)| self.def.called(name)).collect();
            format!("{TURNED} this is Solo: {} does the work, and {} can help.", self.def.roles[COORDINATOR].spec(), crate::crew::def::listed(&helpers))
        } else {
            format!("{TURNED} the crew {name} works in this session: {}.", self.def.roles.iter().map(|(role, def)| format!("{role} {}", def.spec())).collect::<Vec<_>>().join(", "))
        };
        // What the agent was still to hear of the other kind is of no use to it now.
        let now = self.def.called(COORDINATOR);
        self.flow.change_notices(|text| {
            if [TURNED, "The user turned off the role ", "The role ", "The crew "].iter().any(|start| text.starts_with(start)) { return None; }
            // A task that ended still counts. Whose it was has another name now.
            let of = |name: &str| format!("' of {name} ");
            let owner = roles.iter().find(|role| text.starts_with("The background task '") && text.contains(&of(&was.called(role))));
            Some(match owner {
                Some(role) if role == COORDINATOR => text.replace(&of(&was.called(role)), &of(&now)),
                Some(role) => text.replace(&of(&was.called(role)), "' of another agent "),
                None => text.replacen(&format!("The user stopped the {}.", was.whole()), "The user stopped the work.", 1),
            })
        });
        self.notice(&text)?;
        // What the last turn was to do still counts, but not in the words of the other kind.
        if let Some(todo) = self.runtime.unheard.take() {
            let message = todo.info["message"].as_str().unwrap_or_default().to_owned();
            let worked = if todo.info["results"].is_array() { "\n\nOther agents have worked on it already: look at what they changed." } else { "" };
            let mut info = serde_json::json!({"message": message, "takes": todo.info["takes"]});
            for key in ["split", "later"] { if !todo.info[key].is_null() { info[key] = todo.info[key].clone(); } }
            if !message.trim().is_empty() || !todo.images.is_empty() {
                self.runtime.unheard = Some(super::turns::Todo { text: format!("{message}{worked}"), images: todo.images, info, ..Default::default() });
            }
        }
        self.runtime.turned = db::last_event(&self.store.conn, &self.session)?;
        if self.halted == Some(State::Done) { return Ok(()); }
        self.after_commit(|this| match this.wake() {
            Err(error) if !is_lost(&error) => this.atomic(|this| {
                this.event(Entry::new(Kind::Error, &format!("{} did not start: {error:#}", this.def.lead_first())).role(COORDINATOR)).map(drop)
            }),
            woken => woken,
        })
    }

    /// The jobs of a role that is turned off go back to the Coordinator.
    fn hand_back(&mut self, name: &str) -> Result<()> {
        let jobs: Vec<(JobId, String)> = self.flow.open().filter(|(_, job)| job.role == name).map(|(id, job)| (id, job.instruction.clone())).collect();
        // Jobs that a message holds are no longer waited for: the Coordinator has answered since.
        // Nor did anybody wait for a check, which has no instruction.
        let owes = jobs.iter().any(|(_, instruction)| !instruction.is_empty()) && !self.flow.holds();
        for (id, instruction) in jobs {
            self.flow.apply(Input::Cancel(id))?;
            if self.runtime.todo.as_ref().is_some_and(|todo| todo.job == Some(id)) {
                self.runtime.todo = None;
                self.flow.apply(Input::JobDone { job: id, changed: false, finished: false, waits_for: Vec::new() })?;
            }
            self.runtime.given_up.remove(&id);
            self.drop_job(id)?;
            let gone = if self.def.solo { format!("{} is no helper any more.", self.def.title(name)) } else { format!("The user turned off the role {name}.") };
            self.notice(&format!("{gone} Its job was not done: {}", clip(&flat(&instruction), 1_000)))?;
        }
        self.runtime.owes |= owes;
        if owes { self.notice("Do what is left of it yourself or give it to another one, and answer the user.")?; }
        if !self.flow.asks() {
            for (id, _, card) in db::cards(&self.store.conn, &self.session)? { if matches!(card, Card::Rounds) { self.settle(id, None, "withdrawn")?; } }
        }
        self.lift_all(name)
    }
}
