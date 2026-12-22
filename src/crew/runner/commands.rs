//! What the user tells the crew, from the inbox.

use super::turns::End;
use super::*;
use crate::crew::db::{Card, Command};
use crate::crew::def::{Mode, RoleDef, valid_name};
use crate::crew::driver::Applied;
use crate::crew::flow::Input;
use crate::crew::images;
use crate::crew::report::{clip, flat};
use anyhow::Context;
use serde_json::json;

/// Characters of a new session's title, until its agent gives it one.
const TITLE: usize = 80;

impl Runner {
    /// Takes the user's commands. One that does not fit is refused and changes nothing.
    pub(super) fn obey(&mut self) -> Result<bool> {
        let mut moved = false;
        while let Some((id, command)) = db::take(&self.store.conn, &self.session)? {
            let outcome = self.apply(command);
            db::finish(&self.store.conn, id, &outcome)?;
            moved = true;
        }
        Ok(moved)
    }

    fn apply(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Message(text) => {
                ensure!(!text.trim().is_empty(), "the message is empty");
                self.message(&text, Vec::new())
            }
            Command::Images { text, images: files } => {
                ensure!(!files.is_empty(), "no images");
                ensure!(files.len() <= images::MAX_IMAGES, "a message has at most {} images", images::MAX_IMAGES);
                let copies = files.iter().map(|file| images::keep(&self.paths, &self.session, file)).collect::<Result<_>>()?;
                self.message(&text, copies)
            }
            Command::Stop => self.stop(),
            Command::Pause(true) => {
                ensure!(self.halted.is_none(), "the crew does not run");
                self.pause()
            }
            Command::Pause(false) => {
                ensure!(self.halted == Some(State::Paused), "the crew is not paused");
                self.halted = None;
                Ok(())
            }
            Command::Mode(mode) => self.set_mode(mode),
            Command::Decide { request, decision, scope } => self.answer(request, decision, scope),
            Command::Dismiss(job) => db::dismiss(&self.store.conn, &self.session, job),
            Command::Undo { turn, path } => {
                self.record(|recorder| recorder.undo(turn, &path))?;
                self.notice(&format!("The user brought back {} as it was before.", path.display()))
            }
            Command::RunCommand { name, args } => {
                ensure!(self.flow.running().is_none() && !self.works(COORDINATOR), "the crew works; a command needs a crew that rests");
                ensure!(self.live(COORDINATOR).turn.is_none(), "the Coordinator works; a command needs a crew that rests");
                self.flow.apply(Input::Woke(None))?;
                self.halted = None;
                self.begin(COORDINATOR, Todo::command(&name, &args))
            }
            Command::StopTask(task) => {
                let live = self.roles.values_mut().find(|live| live.tasks.iter().any(|known| known.id == task));
                let process = live.and_then(|live| live.process.as_mut()).with_context(|| format!("no background task {task}"))?;
                process.driver.stop_background(&task)
            }
            Command::SetRole { name, role } => self.set_role(&name, role),
            Command::Finish => {
                self.stop()?;
                for role in self.roles.keys().cloned().collect::<Vec<_>>() {
                    self.close(&role)?;
                    self.end_turn(&role, End::Broken("the crew has ended".into()))?;
                }
                // What the user allowed ends with it.
                self.roles.clear();
                self.halted = Some(State::Done);
                Ok(())
            }
        }
    }

    fn message(&mut self, text: &str, images: Vec<PathBuf>) -> Result<()> {
        self.event(Entry::new(Kind::User, text).with(json!({"images": images})))?;
        if self.halted == Some(State::Paused) { self.set_aside()?; }
        self.flow.apply(Input::User(text.into()))?;
        self.halted = None;
        self.save_flow()?;
        for (id, _, card) in db::cards(&self.store.conn, &self.session)? {
            if matches!(card, Card::Rounds) { self.settle(id, None, "withdrawn")?; }
        }
        if self.store.session(&self.session)?.title == PLACEHOLDER_TITLE { self.store.sync_title(&self.session, &clip(&flat(text), TITLE))?; }
        self.store.touch_session(&self.session)
    }

    fn set_mode(&mut self, mode: Mode) -> Result<()> {
        self.def.mode = mode;
        db::save_def(&self.store.conn, &self.session, &self.def)?;
        let mut later = Vec::new();
        for (role, live) in &mut self.roles {
            let Some(process) = &mut live.process else { continue };
            // A process that does not take the mode has to start with it.
            let applied = process.driver.set_mode(mode).unwrap_or(Applied::Restart);
            live.restart |= applied == Applied::Restart;
            if applied != Applied::Now && live.turn.is_some() { later.push(role.clone()); }
        }
        if !later.is_empty() {
            let text = format!("{} keeps the old limits of its process until its next turn. frag asks by the new mode already.", later.join(", "));
            self.event(Entry::new(Kind::Notice, &text))?;
        }
        Ok(())
    }

    /// Changes a role, or turns it off without a definition.
    fn set_role(&mut self, name: &str, role: Option<RoleDef>) -> Result<()> {
        ensure!(valid_name(name), "'{name}' is no name for a role");
        ensure!(self.roles.get(name).is_none_or(|live| live.turn.is_none()), "{name} works now");
        let mut def = self.def.clone();
        let old = match &role {
            Some(role) => def.roles.insert(name.into(), role.clone()),
            None => Some(def.roles.remove(name).with_context(|| format!("no role '{name}'"))?),
        };
        def.validate()?;
        let other_agent = old.as_ref().zip(role.as_ref()).is_some_and(|(old, new)| old.agent != new.agent);
        let other_model = old.as_ref().zip(role.as_ref()).is_some_and(|(old, new)| old.model != new.model);
        if other_agent && name == COORDINATOR { self.locks[1] = ActiveSessionLock::try_acquire_agent(&self.paths, &self.session, def.roles[name].agent)?; }
        self.close(name)?;
        if role.is_none() { self.hand_back(name)?; }
        self.def = def;
        db::save_def(&self.store.conn, &self.session, &self.def)?;
        self.flow.set_after_changes(after_changes(&self.def));
        // The Coordinator's first text lists the roles.
        self.live(COORDINATOR).restart = true;
        if other_agent || role.is_none() {
            // Another agent has not seen what the user allowed, nor the session.
            db::set_native(&self.store.conn, &self.session, name, None)?;
            self.live(name).grants.clear();
        }
        if other_agent || other_model {
            self.live(name).hits = 0;
            self.lift(name, None)?;
        }
        self.save_flow()
    }

    /// The jobs of a role that is turned off go back to the Coordinator.
    fn hand_back(&mut self, name: &str) -> Result<()> {
        let jobs: Vec<(JobId, String)> = self.flow.open().filter(|(_, job)| job.role == name).map(|(id, job)| (id, job.instruction.clone())).collect();
        for (id, instruction) in jobs {
            self.flow.apply(Input::Cancel(id))?;
            self.drop_job(id)?;
            self.notice(&format!("The user turned off the role {name}. Its job was not done: {}", clip(&flat(&instruction), 1_000)))?;
        }
        self.lift(name, None)
    }
}
