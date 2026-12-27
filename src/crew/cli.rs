//! `frag crew`: crews without the window. A command goes to the crew's own process, which is started when there is
//! none; a message is then followed until the crew rests.

use super::db::{self, Command, Decision, Event, Fate, Kind, Scope, State};
use super::def::CrewDef;
use super::runner::Runner;
use crate::cli::{Ctx, home_rel, plain, relative_time, short, truncate};
use crate::config::{CREWS_OFF, Paths};
use crate::host::{self, crew::Crews};
use crate::launch;
use crate::model::now_ms;
use crate::store::Store;
use anyhow::{Result, bail, ensure};
use clap::{Subcommand, ValueEnum};
use serde_json::Value;
use std::fmt::Write as _;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::Duration;

/// Between two looks at the crew.
const PAUSE: Duration = Duration::from_millis(100);

#[derive(Subcommand)]
pub enum CrewCmd {
    /// Make a crew in this folder
    New {
        /// What it should do first
        message: Option<String>,
        /// A crew of config.toml
        #[arg(long, default_value = "default")]
        crew: String,
        /// Go on with an ordinary session as a crew
        #[arg(long)]
        session: Option<String>,
        /// Keep the crew from the team of its folder, and withdraw the shared session it goes on with
        #[arg(long)]
        private: bool,
    },
    /// Open a crew's window; without a terminal show its log and let it go on
    Open {
        session: String,
        /// The terminal of herdr-app to go to when the window closes
        #[arg(long, hide = true)]
        back: Option<String>,
    },
    /// Write to a crew
    Say {
        session: String,
        text: String,
        /// Send an image with it
        #[arg(long = "image")]
        images: Vec<PathBuf>,
    },
    /// Answer a question of frag
    Answer {
        session: String,
        /// Its number
        question: i64,
        answer: Answer,
        /// Why not
        reason: Vec<String>,
    },
    /// List crews, the last used first
    Ls,
    /// Show what happened in a crew
    Log { session: String },
    /// Stop what a crew does and drop what waits
    Stop {
        session: String,
        /// Stop the running tasks too
        #[arg(long, conflicts_with = "leave_tasks")]
        stop_tasks: bool,
        /// Keep background tasks running when their agent supports it
        #[arg(long)]
        leave_tasks: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Answer {
    /// Yes, this time
    Once,
    /// Yes, until the crew ends
    Crew,
    No,
    UseAlternative,
    Wait,
}

pub fn run(command: CrewCmd) -> Result<()> {
    let mut ctx = Ctx::open()?;
    let works = matches!(command, CrewCmd::New { .. } | CrewCmd::Open { .. } | CrewCmd::Say { .. } | CrewCmd::Answer { .. });
    ensure!(ctx.cfg.frag.crew || !works, CREWS_OFF);
    let (session, command) = match command {
        CrewCmd::Ls => return show(&list(&ctx.store, &ctx.paths)?),
        CrewCmd::Log { session } => return show(&log(&ctx.store, &crew(&ctx.store, &session)?)?),
        CrewCmd::New { message, crew, session, private } => {
            let def = CrewDef::load(&ctx.cfg, &crew)?;
            // The Coordinator goes on with the newest native session.
            if session.is_some() { ctx.refresh()?; }
            let session = session.map(|id| ctx.store.resolve_session(&id)).transpose()?;
            let runner = Runner::create_with_privacy(
                Store::open(&ctx.paths.db)?, &ctx.paths, def, &crew, session.as_deref(), &std::env::current_dir()?, private,
            )?;
            let session = runner.session().to_owned();
            show(&format!("crew {}\n", short(&session)))?;
            let Some(message) = message else { return Ok(()) };
            (session, Some(Command::Message(message)))
        }
        CrewCmd::Open { session, back } => {
            let session = crew(&ctx.store, &session)?;
            if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                crate::tui::run(Some(session))?;
                if let Some((app, back)) = crate::herdr_app::HerdrApp::current().zip(back) { app.back(&back); }
                return Ok(());
            }
            show(&log(&ctx.store, &session)?)?;
            let paused = db::state(&ctx.store.conn, &session)? == State::Paused;
            (session, paused.then_some(Command::Pause(false)))
        }
        CrewCmd::Say { session, text, images } => {
            let images = images.iter().map(std::path::absolute).collect::<std::io::Result<Vec<_>>>()?;
            let command = if images.is_empty() { Command::Message(text) } else { Command::Images { text, images, numbers: Vec::new() } };
            (crew(&ctx.store, &session)?, Some(command))
        }
        CrewCmd::Answer { session, question, answer, reason } => {
            let (decision, scope) = match answer {
                Answer::UseAlternative => (Decision::UseAlternative, Scope::Once),
                Answer::Wait => (Decision::WaitForQuota, Scope::Once),
                Answer::Once => (Decision::Allow, Scope::Once),
                Answer::Crew => (Decision::Allow, Scope::Crew),
                Answer::No => (Decision::Deny { reason: reason.join(" ") }, Scope::Once),
            };
            ensure!(reason.is_empty() || matches!(answer, Answer::No), "a reason goes only with 'no'");
            (crew(&ctx.store, &session)?, Some(Command::Decide { request: question, decision, scope }))
        }
        CrewCmd::Stop { session, stop_tasks, leave_tasks } => {
            let stop_tasks = (stop_tasks || leave_tasks).then_some(stop_tasks);
            (crew(&ctx.store, &session)?, Some(Command::StopWithTasks { stop_tasks }))
        }
    };
    let dir = host::dir_of(&ctx.paths.data_dir)?;
    let crews = Crews::new(&ctx.store, &ctx.paths, &dir);
    // Nothing runs, and no process may start only to be stopped.
    if !ctx.cfg.frag.crew && !crews.runs(&session) { return show("the crew does not run\n"); }
    match command {
        Some(command @ (Command::Decide { .. } | Command::StopWithTasks { .. })) => {
            taken(&ctx.store, &crews, &session, &command)?;
            show(&format!("done; frag crew log {} shows what the crew does\n", short(&session)))
        }
        command => follow(&ctx.store, &crews, &session, command.as_ref(), &mut crate::cli::Out::Ends),
    }
}

fn show(text: &str) -> Result<()> { Ok(crate::cli::Out::Ends.write_all(text.as_bytes())?) }

/// The id of a crew from its start.
fn crew(store: &Store, id: &str) -> Result<String> {
    let session = store.resolve_session(id)?;
    ensure!(store.is_crew_session(&session)?, "session {} is no crew", short(&session));
    Ok(session)
}

/// Gives a crew a command, or lets it go on without one, and writes what happens until the crew rests. A question
/// about a permission does not end it: the agent waits for the answer. The crew does not need this to go on.
pub(super) fn follow(store: &Store, crews: &Crews, session: &str, command: Option<&Command>, out: &mut impl Write) -> Result<()> {
    let mut last = db::events(&store.conn, session, 0)?.last().map_or(0, |event| event.id);
    match command {
        Some(command) => taken(store, crews, session, command)?,
        None if goes_on(db::state(&store.conn, session)?) => crews.wake(session)?,
        None => {}
    }
    let state = loop {
        // The state first: what led to it is written by then.
        let (runs, state) = (crews.runs(session), db::state(&store.conn, session)?);
        for event in db::events(&store.conn, session, last)? {
            last = event.id;
            if let Some(text) = line(session, &event) { out.write_all(text.as_bytes())?; }
        }
        out.flush()?;
        if !goes_on(state) { break state; }
        ensure!(runs, "the crew's process has ended; frag crew open {} goes on", short(session));
        std::thread::sleep(PAUSE);
    };
    if state == State::Paused { writeln!(out, "paused; frag crew open {} goes on", short(session))?; }
    Ok(out.write_all(open_items(store, session)?.as_bytes())?)
}

/// Whether a crew in this state goes on without the user. The process of one that asks for a permission still works on
/// it; a new process takes the question back.
fn goes_on(state: State) -> bool { matches!(state, State::Works | State::Waits | State::Asks) }

/// Gives a crew a command and waits until it is done. One that a process had taken is never given to the next.
pub(super) fn taken(store: &Store, crews: &Crews, session: &str, command: &Command) -> Result<()> {
    // A crew that ends meanwhile needs no stop.
    let sent = |id: Result<i64>| match id {
        Err(_) if crews.ended(session, command)? => Ok(None),
        id => id.map(Some),
    };
    let Some(mut id) = sent(crews.tell(session, command))? else { return Ok(()) };
    loop {
        let runs = crews.runs(session);
        match db::fate(&store.conn, id)? {
            Fate::Applied => return Ok(()),
            Fate::Refused(why) => bail!("{why}"),
            Fate::UnknownOutcome => bail!("the crew's process ended while it did this; unknown outcome"),
            Fate::Cancelled => bail!(NOT_DONE),
            Fate::Taken => ensure!(runs, "the crew's process ended while it did this; unknown outcome"),
            // Unless it was taken just now: then its answer counts.
            Fate::Waits if crews.ended(session, command)? && db::cancel(&store.conn, id)? => return Ok(()),
            Fate::Waits => match sent(crews.again(session, id, command))? {
                Some(now) => id = now,
                None => return Ok(()),
            },
        }
        std::thread::sleep(PAUSE);
    }
}

/// Why a command came to nothing without a reason of its own.
pub const NOT_DONE: &str = "the crew's process ended before it did this; try again";

pub(super) fn list(store: &Store, paths: &Paths) -> Result<String> {
    let crews = db::crews(&store.conn)?;
    if crews.is_empty() { return Ok("no crews\n".into()); }
    let now = now_ms();
    let mut text = String::new();
    for crew in crews {
        let word = word(crew.state, launch::is_session_active(paths, &crew.session));
        let _ = writeln!(text, "{}  {:<9}  {:<10}  {:<8}  {:<40}  {}", short(&crew.session), word, truncate(&crew.name, 10),
            relative_time(Some(crew.updated_at), now), truncate(&crew.title, 40), home_rel(paths, &crew.cwd));
    }
    Ok(text)
}

/// The state of a crew in one word. One that should go on needs its process.
pub fn word(state: State, runs: bool) -> &'static str {
    match state {
        State::Works | State::Waits | State::Asks if !runs => "stopped",
        State::Works => "works",
        State::NeedsYou | State::Asks => "needs you",
        State::Waits => "waits",
        State::Idle => "idle",
        State::Paused => "paused",
        State::Done => "done",
    }
}

pub fn log(store: &Store, session: &str) -> Result<String> {
    let events = db::events(&store.conn, session, 0)?;
    let lines: String = events.iter().filter_map(|event| line(session, event)).collect();
    Ok(lines + &open_items(store, session)?)
}

pub fn open_items(store: &Store, session: &str) -> Result<String> {
    let mut text = String::new();
    for (job, items) in db::open_items(&store.conn, session)? {
        // Each item begins with its role.
        let owner = if job == 0 { String::new() } else { format!("job {job}: ") };
        for item in items { let _ = writeln!(text, "open: {owner}{}", plain(&item)); }
    }
    Ok(text)
}

/// An event as the user reads it. What an agent did on the way is left out.
pub fn line(session: &str, event: &Event) -> Option<String> {
    let role = event.role.as_deref().unwrap_or("frag");
    let text = plain(event.text.trim_end());
    Some(match event.kind {
        Kind::User => format!("> {text}\n"),
        Kind::NotSent => format!("not sent: {text}\n"),
        Kind::Answer => {
            let open = event.payload["open"].as_array().into_iter().flatten().filter_map(Value::as_str);
            open.fold(format!("{text}\n"), |all, item| format!("{all}open: {}\n", plain(item)))
        }
        Kind::Question => {
            let options: Vec<&str> = event.payload["options"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let options = if options.is_empty() { String::new() } else { format!(" ({})", plain(&options.join(" / "))) };
            format!("? {text}{options}\n  frag crew say {} \"…\" answers\n", short(session))
        }
        Kind::Job if event.text.is_empty() => format!("job for {role}: check the changes\n"),
        Kind::Job => format!("job for {role}: {text}\n"),
        Kind::Result => {
            let status = event.payload["status"].as_str().unwrap_or_default();
            let declared = event.payload["declared_status"].as_str().filter(|declared| *declared != status)
                .map_or_else(String::new, |declared| format!(" (reported {declared})"));
            format!("{role}, {status}{declared}: {text}\n")
        }
        Kind::Changes => format!("{role} changed:\n{text}\n"),
        Kind::Card => {
            let answers = event.payload["answers"].as_str().unwrap_or("once|crew|no [why]");
            format!("! {role}: {text}\n  frag crew answer {} {} {answers}\n", short(session), event.payload["card"])
        }
        Kind::Settled => format!("  {text}\n"),
        Kind::Refused => {
            let why = super::report::why_refused(&event.payload).map_or_else(String::new, |why| format!("  because: {why}\n"));
            format!("{role} was refused: {text}\n{why}")
        }
        Kind::Notice | Kind::Undo => format!("- {text}\n"),
        Kind::Error => format!("error: {role}: {text}\n"),
        Kind::Turn | Kind::TurnEnd | Kind::Plan | Kind::Said | Kind::Thinking | Kind::Tool | Kind::ToolEnd | Kind::Command | Kind::File | Kind::Subagent => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::set_crew;
    use crate::host::{HostInfo, HostKind};
    use crate::model::AgentKind;

    #[test]
    fn a_crew_that_ended_meanwhile_is_stopped_while_crews_are_off() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(root.path());
        paths.ensure().unwrap();
        let open = || Store::open(&paths.db).unwrap();
        let sid = Runner::create(open(), &paths, CrewDef::built_in(), "default", None, root.path()).unwrap().session().to_owned();
        let (dir, store) = (root.path().join("hosts"), open());
        set_crew(&paths, false).unwrap();
        let crews = Crews::with_spawn(&store, &paths, &dir, Box::new(|_| panic!("no process")));
        let stop = Command::StopWithTasks { stop_tasks: None };
        // It ended before the command was sent.
        taken(&store, &crews, &sid, &stop).unwrap();
        // It ends after the command was sent, without taking it.
        let info = HostInfo { kind: HostKind::Crew, ..crate::running::tests::info("c1", Some(&sid), AgentKind::Claude, root.path()) };
        crate::running::tests::put(&dir, &info);
        let ends = {
            let record = dir.join("c1.json");
            std::thread::spawn(move || {
                std::thread::sleep(PAUSE * 3);
                std::fs::remove_file(record).unwrap();
            })
        };
        taken(&store, &crews, &sid, &stop).unwrap();
        ends.join().unwrap();
        // What would start something is still refused.
        assert_eq!(taken(&store, &crews, &sid, &Command::Message("go".into())).unwrap_err().to_string(), CREWS_OFF);
    }
}
