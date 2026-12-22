//! `frag crew`: crews without the window. A command goes to the frag that runs the crew; when there is none, the
//! crew runs here until it rests.

use super::db::{self, Card, Command, Decision, Event, Fate, Kind, Scope, State};
use super::def::CrewDef;
use super::runner::{Progress, Runner};
use crate::cli::{Ctx, home_rel, plain, relative_time, short, truncate};
use crate::config::Paths;
use crate::launch::ActiveSessionLock;
use crate::model::now_ms;
use crate::store::Store;
use anyhow::{Result, bail, ensure};
use clap::{Subcommand, ValueEnum};
use serde_json::Value;
use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Between two looks at the agents while nothing moves.
const PAUSE: Duration = Duration::from_millis(50);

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
    },
    /// Show a crew and let it go on
    Open { session: String },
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
        reason: Option<String>,
    },
    /// List crews, the last used first
    Ls,
    /// Show what happened in a crew
    Log { session: String },
    /// Stop what a crew does and drop what waits
    Stop { session: String },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Answer {
    /// Yes, this time
    Once,
    /// Yes, until the crew ends
    Crew,
    No,
}

pub fn run(command: CrewCmd) -> Result<()> {
    let mut ctx = Ctx::open()?;
    let command = match command {
        CrewCmd::Ls => return show(&list(&ctx.store, &ctx.paths)?),
        CrewCmd::New { message, crew, session } => {
            let def = CrewDef::load(&ctx.cfg, &crew)?;
            // The Coordinator goes on with the newest native session.
            if session.is_some() { ctx.refresh()?; }
            let session = session.map(|id| ctx.store.resolve_session(&id)).transpose()?;
            let mut runner = Runner::create(Store::open(&ctx.paths.db)?, &ctx.paths, def, &crew, session.as_deref(), &std::env::current_dir()?)?;
            show(&format!("crew {}\n", short(runner.session())))?;
            let Some(message) = message else { return Ok(()) };
            let id = db::send(&ctx.store.conn, runner.session(), &Command::Message(message))?;
            return here(&ctx.store, &mut runner, Some(id));
        }
        CrewCmd::Open { session } => {
            let session = crew(&ctx.store, &session)?;
            show(&log(&ctx.store, &session)?)?;
            let mut runner = Runner::restore(Store::open(&ctx.paths.db)?, &ctx.paths, &session)?;
            let paused = db::load(&ctx.store.conn, &session)?.state == State::Paused;
            let id = if paused { Some(db::send(&ctx.store.conn, &session, &Command::Pause(false))?) } else { None };
            return here(&ctx.store, &mut runner, id);
        }
        CrewCmd::Log { session } => return show(&log(&ctx.store, &crew(&ctx.store, &session)?)?),
        CrewCmd::Say { session, text, images } if images.is_empty() => (session, Command::Message(text)),
        CrewCmd::Say { session, text, images } => {
            let images = images.iter().map(std::path::absolute).collect::<std::io::Result<_>>()?;
            (session, Command::Images { text, images })
        }
        CrewCmd::Answer { session, question, answer, reason } => {
            let (decision, scope) = match answer {
                Answer::Once => (Decision::Allow, Scope::Once),
                Answer::Crew => (Decision::Allow, Scope::Crew),
                Answer::No => (Decision::Deny { reason: reason.clone().unwrap_or_default() }, Scope::Once),
            };
            ensure!(reason.is_none() || matches!(answer, Answer::No), "a reason goes only with 'no'");
            (session, Command::Decide { request: question, decision, scope })
        }
        CrewCmd::Stop { session } => (session, Command::Stop),
    };
    let (session, command) = (crew(&ctx.store, &command.0)?, command.1);
    if ActiveSessionLock::try_acquire(&ctx.paths, &session).is_err() {
        let id = db::send(&ctx.store.conn, &session, &command)?;
        answered(&ctx.store, id, 80, Duration::from_millis(250))?;
        return show(&format!("done; frag crew log {} shows what the crew does\n", short(&session)));
    }
    let mut runner = Runner::restore(Store::open(&ctx.paths.db)?, &ctx.paths, &session)?;
    let id = db::send(&ctx.store.conn, &session, &command)?;
    here(&ctx.store, &mut runner, Some(id))
}

fn show(text: &str) -> Result<()> { Ok(std::io::stdout().write_all(text.as_bytes())?) }

/// The id of a crew from its start.
fn crew(store: &Store, id: &str) -> Result<String> {
    let session = store.resolve_session(id)?;
    ensure!(store.is_crew_session(&session)?, "session {} is no crew", short(&session));
    Ok(session)
}

/// Runs a crew in this terminal. Ctrl+C pauses it.
fn here(store: &Store, runner: &mut Runner, command: Option<i64>) -> Result<()> {
    static STOP: AtomicBool = AtomicBool::new(false);
    extern "C" fn on_signal(_: libc::c_int) { STOP.store(true, Ordering::Relaxed); }
    // SAFETY: the handler only stores into an atomic.
    unsafe {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] { libc::signal(signal, on_signal as *const () as libc::sighandler_t); }
    }
    drive(store, runner, command, &mut std::io::stdout(), &|| STOP.load(Ordering::Relaxed))
}

/// Steps until the crew rests or only a new command can move it, and writes what happens. A question about a
/// permission keeps it running: the agent waits for the answer.
pub(super) fn drive(store: &Store, runner: &mut Runner, command: Option<i64>, out: &mut impl Write, stop: &dyn Fn() -> bool) -> Result<()> {
    let session = runner.session().to_owned();
    let mut last = db::events(&store.conn, &session, 0)?.last().map_or(0, |event| event.id);
    let mut stopped = false;
    let state = loop {
        if stop() && !stopped {
            db::send(&store.conn, &session, &Command::Pause(true))?;
            stopped = true;
        }
        let progress = runner.step()?;
        for event in db::events(&store.conn, &session, last)? {
            last = event.id;
            if let Some(text) = line(&session, &event) { out.write_all(text.as_bytes())?; }
        }
        out.flush()?;
        let Progress::Rests(state) = progress else { continue };
        let asks = db::cards(&store.conn, &session)?.iter().any(|(_, _, card)| matches!(card, Card::Permission { .. }));
        if stopped || !asks && !matches!(state, State::Works | State::Waits) { break state; }
        std::thread::sleep(PAUSE);
    };
    if state == State::Paused { writeln!(out, "paused; frag crew open {} goes on", short(&session))?; }
    out.write_all(open_items(store, &session)?.as_bytes())?;
    match command.map(|id| db::fate(&store.conn, id)).transpose()? {
        Some(Fate::Refused(why)) => bail!("{why}"),
        _ => Ok(()),
    }
}

/// Waits until the frag that runs the crew has done a command.
pub(super) fn answered(store: &Store, command: i64, looks: u32, pause: Duration) -> Result<()> {
    let mut look = 0;
    loop {
        match db::fate(&store.conn, command)? {
            Fate::Applied => return Ok(()),
            Fate::Refused(why) => bail!("{why}"),
            Fate::Cancelled => bail!("the crew was opened again and did not take it"),
            Fate::Waits if look >= looks && db::cancel(&store.conn, command)? => bail!("the session is open, but no frag took the command"),
            Fate::Waits | Fate::Taken => {}
        }
        look += 1;
        std::thread::sleep(pause);
    }
}

pub(super) fn list(store: &Store, paths: &Paths) -> Result<String> {
    let crews = db::crews(&store.conn)?;
    if crews.is_empty() { return Ok("no crews\n".into()); }
    let now = now_ms();
    let mut text = String::new();
    for crew in crews {
        let _ = writeln!(text, "{}  {:<9}  {:<10}  {:<8}  {:<40}  {}", short(&crew.session), name(crew.state), truncate(&crew.name, 10),
            relative_time(Some(crew.updated_at), now), truncate(&crew.title, 40), home_rel(paths, &crew.cwd));
    }
    Ok(text)
}

fn name(state: State) -> &'static str {
    match state {
        State::Works => "works",
        State::NeedsYou => "needs you",
        State::Waits => "waits",
        State::Idle => "idle",
        State::Paused => "paused",
        State::Done => "done",
    }
}

pub(super) fn log(store: &Store, session: &str) -> Result<String> {
    let events = db::events(&store.conn, session, 0)?;
    let lines: String = events.iter().filter_map(|event| line(session, event)).collect();
    Ok(lines + &open_items(store, session)?)
}

fn open_items(store: &Store, session: &str) -> Result<String> {
    let mut text = String::new();
    for (job, items) in db::open_items(&store.conn, session)? {
        for item in items { let _ = writeln!(text, "open: job {job}: {}", plain(&item)); }
    }
    Ok(text)
}

/// An event as the user reads it. What an agent did on the way is left out.
fn line(session: &str, event: &Event) -> Option<String> {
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
            format!("? {text}{options}\n")
        }
        Kind::Job if event.text.is_empty() => format!("job for {role}: check the changes\n"),
        Kind::Job => format!("job for {role}: {text}\n"),
        Kind::Result => format!("{role}, {}: {text}\n", event.payload["status"].as_str().unwrap_or_default()),
        Kind::Changes => format!("{role} changed:\n{text}\n"),
        Kind::Card => format!("! {role}: {text}\n  frag crew answer {} {} once|crew|no [why]\n", short(session), event.payload["card"]),
        Kind::Settled => format!("  {text}\n"),
        Kind::Refused => format!("{role} was refused: {text}\n"),
        Kind::Notice => format!("- {text}\n"),
        Kind::Error => format!("error: {role}: {text}\n"),
        Kind::Turn | Kind::TurnEnd | Kind::Said | Kind::Tool | Kind::ToolEnd | Kind::Command | Kind::File | Kind::Subagent => return None,
    })
}
