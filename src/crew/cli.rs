use super::changes::EndAction;
use super::db;
use super::driver::mock::Script;
use super::driver::{DriverSource, RealFactory};
use super::engine::{self, Command, Engine, NewCrew};
use super::model::{Approvals, Changes};
use crate::config::{Config, Paths};
use crate::store::Store;
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::json;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum CrewCmd {
    /// Start a crew
    New(NewArgs),
    /// List crews, newest activity first
    Ls {
        /// Include crews whose session is archived
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show a crew's current state and tasks
    Show { id: String },
    /// Show the crew's event log
    Log {
        id: String,
        /// Keep printing new events until the crew stops (Ctrl-C exits)
        #[arg(long, short)]
        follow: bool,
    },
    /// Continue a stopped or paused crew in the foreground
    Run { id: String },
    /// Send the coordinator a message (start it with @role to address another role)
    Message { id: String, #[arg(required = true)] text: Vec<String> },
    /// Answer a question or permission request (allow or deny) the crew is waiting on
    Answer { id: String, request: i64, #[arg(required = true)] text: Vec<String> },
    /// Run proposed tasks by their numbers (the console's `/fix 2 3`)
    RunTasks { id: String, #[arg(required = true)] tasks: Vec<i64> },
    /// Change the approvals mode for new turns
    Approvals { id: String, mode: Approvals, #[arg(long)] confirm: Option<String> },
    /// Pause a running crew
    Pause { id: String },
    /// Resume a crew that is paused
    Resume { id: String },
    /// Stop a crew and clear its queue
    Stop { id: String },
    /// Restore a task's recorded files (type `--confirm undo`)
    Undo { id: String, task: i64, #[arg(long)] path: Option<PathBuf>, #[arg(long)] confirm: String },
    /// Close the crew branch: merge, keep or discard (discard needs `--confirm discard`)
    Finish { id: String, action: BranchAction, #[arg(long)] confirm: Option<String> },
    #[command(hide = true)]
    Hook { #[command(subcommand)] action: HookAction },
    #[command(hide = true)]
    Mock { id: String, #[arg(long)] script: PathBuf, #[command(subcommand)] action: MockAction },
}

#[derive(Args)]
pub struct NewArgs {
    #[arg(long)]
    title: Option<String>,
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[arg(long, default_value = "default")]
    preset: String,
    #[arg(long)]
    changes: Option<Changes>,
    #[arg(long)]
    track: Vec<PathBuf>,
    #[arg(long)]
    approvals: Option<Approvals>,
    #[arg(long, hide = true)]
    confirm_bypass: Option<String>,
    #[arg(long, hide = true)]
    driver: Option<String>,
    #[arg(long, hide = true)]
    script: Option<PathBuf>,
    #[arg(long)]
    prompt: Option<String>,
}

#[derive(Subcommand)]
pub enum HookAction { PreTool }

#[derive(Subcommand)]
pub enum MockAction {
    Run,
    Message { text: String },
    Approvals { mode: Approvals, #[arg(long)] confirm: Option<String> },
    Answer { text: String },
    Permission { decision: PermissionDecision },
    Pause,
    Resume,
    Stop,
    Undo { task: i64, #[arg(long)] path: Option<PathBuf>, #[arg(long)] confirm: String },
    Finish { action: BranchAction, #[arg(long)] confirm: Option<String> },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum PermissionDecision { Allow, Deny }

#[derive(Clone, Copy, ValueEnum)]
pub enum BranchAction { Merge, Keep, Discard }

impl From<MockAction> for Command {
    fn from(action: MockAction) -> Self {
        match action {
            MockAction::Run => Command::Run,
            MockAction::Message { text } => Command::Message(text),
            MockAction::Approvals { mode, confirm } => Command::Approvals(mode, confirm),
            MockAction::Answer { text } => Command::Answer(text),
            MockAction::Permission { decision } => Command::Permission(matches!(decision, PermissionDecision::Allow)),
            MockAction::Pause => Command::Pause,
            MockAction::Resume => Command::Resume,
            MockAction::Stop => Command::Stop,
            MockAction::Undo { task, path, confirm } => Command::Undo(task, path, confirm),
            MockAction::Finish { action, confirm } => Command::Finish(match action {
                BranchAction::Merge => EndAction::Merge,
                BranchAction::Keep => EndAction::Keep,
                BranchAction::Discard => EndAction::Discard,
            }, confirm),
        }
    }
}

pub(crate) fn script(path: &Path) -> Result<Script> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let file = std::fs::File::open(path).with_context(|| format!("opening fixture {}", path.display()))?;
    ensure!(file.metadata()?.is_file(), "mock fixture must be a regular file");
    let mut buffer = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut buffer)?;
    ensure!(buffer.len() as u64 <= LIMIT, "mock fixture exceeds 8 MiB");
    serde_json::from_slice(&buffer).with_context(|| format!("parsing fixture {}", path.display()))
}

fn open() -> Result<(Paths, Store)> {
    let paths = Paths::from_env()?;
    paths.ensure()?;
    let store = Store::open(&paths.db)?;
    Ok((paths, store))
}

fn real_engine(store: Store, paths: Paths, id: &str) -> Result<Engine> {
    Engine::restore(store, paths, id, DriverSource::Real(Box::new(RealFactory)))
        .context("cannot open the crew with real agents (a mock crew is driven by `frag crew mock`)")
}

/// Acts on a crew by id: through the DB inbox when an engine is running it, directly otherwise.
fn act(id: &str, command: Command, request: Option<i64>) -> Result<()> {
    let (paths, store) = open()?;
    let id = store.resolve_session(id)?;
    db::crew(&store.conn, &id)?;
    let Some(item) = engine::enqueue_running_user(&store, &paths, &id, &command, request)? else {
        let engine = real_engine(store, paths, &id)?;
        let status = engine::apply_direct(engine, command, request)?;
        println!("{id}\t{status}");
        if status == "running" {
            println!("no engine is running this crew; `frag crew run {id}` continues it");
        }
        return Ok(());
    };
    // The engine reads its inbox between steps; give it a moment to answer.
    match await_item(&store, &id, item, 80, std::time::Duration::from_millis(250))? {
        Some(status) => println!("{id}\t{} by the running crew", status),
        None => bail!("the engine did not pick up the command in 20 s: cancelled (nothing was applied)"),
    }
    Ok(())
}

/// Waits for the engine to resolve a user command. `Some(status)` when it did (rejected is an
/// error); `None` after `polls` polls, when the command was cancelled so it cannot apply later.
pub(super) fn await_item(store: &Store, id: &str, item: i64, polls: u32, pause: std::time::Duration) -> Result<Option<String>> {
    let (mut left, mut grace) = (polls, 40);
    loop {
        let (status, answer) = db::inbox_result(&store.conn, id, item)?;
        match status.as_str() {
            "pending" if left == 0 => {
                if db::cancel_pending_user(&store.conn, id, item, "not picked up by the engine")? {
                    return Ok(None);
                }
                // Lost the race: the engine took it just now; the next read shows its outcome.
            }
            "pending" => {
                left -= 1;
                std::thread::sleep(pause);
            }
            // The engine is applying it, so it can no longer be cancelled; wait a bounded time.
            "taken" => {
                grace -= 1;
                ensure!(grace > 0, "the engine took the command but never finished it");
                std::thread::sleep(pause);
            }
            "rejected" => bail!("{}", answer.and_then(|a| serde_json::from_str::<String>(&a).ok()).unwrap_or_else(|| "rejected".into())),
            other => return Ok(Some(other.to_owned())),
        }
    }
}

pub(super) fn ls_text(crews: &[db::CrewSummary], now: i64) -> String {
    use crate::cli::{relative_time, short, truncate};
    let mut text = String::new();
    for crew in crews {
        let archived = if crew.session_status == "active" { String::new() } else { format!("  [{}]", crew.session_status) };
        let task = crew.current_task.as_deref().map(|t| truncate(t, 32)).unwrap_or_else(|| "-".into());
        text.push_str(&format!(
            "{:<8}  {:<32}  {:<8} {:>3}/{:<3} {:<32}  {:<8} {:<9} {}{archived}\n",
            short(&crew.id), truncate(&crew.title, 32), crew.status, crew.tasks_done, crew.tasks_total, task,
            crew.approvals, crew.changes, relative_time(Some(crew.last_activity_at), now),
        ));
    }
    text
}

/// Prints the events after `after` as JSON lines; returns the last id printed (or `after`).
fn print_events(store: &Store, id: &str, after: i64, out: &mut impl std::io::Write) -> Result<i64> {
    let mut last = after;
    for event in db::events_after(&store.conn, id, after)? {
        writeln!(out, "{}", serde_json::to_string(&event)?)?;
        last = event.id;
    }
    out.flush()?;
    Ok(last)
}

static FOLLOW_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `frag crew log --follow`: polls the DB for new events until the crew is stopped or done, or
/// Ctrl-C (which only ends the follow; the crew keeps running).
fn follow_log(store: &Store, id: &str, out: &mut impl std::io::Write, pause: std::time::Duration) -> Result<()> {
    use std::sync::atomic::Ordering;
    extern "C" fn on_signal(_: libc::c_int) {
        FOLLOW_STOP.store(true, Ordering::Relaxed);
    }
    FOLLOW_STOP.store(false, Ordering::Relaxed);
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic flag.
    let previous = unsafe { libc::signal(libc::SIGINT, handler) };
    let result = follow_until(store, id, out, pause, || FOLLOW_STOP.load(Ordering::Relaxed));
    // SAFETY: restores the handler saved above.
    unsafe { libc::signal(libc::SIGINT, previous) };
    result
}

pub(super) fn follow_until(store: &Store, id: &str, out: &mut impl std::io::Write, pause: std::time::Duration, stop: impl Fn() -> bool) -> Result<()> {
    let mut last = 0;
    loop {
        last = print_events(store, id, last, out)?;
        let status = db::crew(&store.conn, id)?.status;
        if matches!(status.as_str(), "stopped" | "done") {
            // Events written together with the final status.
            print_events(store, id, last, out)?;
            return Ok(());
        }
        if stop() {
            return Ok(());
        }
        std::thread::sleep(pause);
    }
}

pub fn run(command: CrewCmd) -> Result<()> {
    match command {
        CrewCmd::Hook { action: HookAction::PreTool } => {
            if let Err(error) = super::hook::run() {
                eprintln!("{error:#}");
                std::process::exit(2);
            }
        }
        CrewCmd::New(args) => {
            let mock = match args.driver.as_deref() {
                Some("mock") => Some(script(args.script.as_deref().context("--script is required for MockDriver")?)?),
                None => None,
                Some(other) => bail!("unknown driver {other}"),
            };
            let cwd = match (args.cwd.as_deref(), mock.is_some()) {
                (Some(cwd), _) => cwd.to_owned(),
                (None, false) => std::env::current_dir()?,
                (None, true) => bail!("--cwd is required for MockDriver"),
            };
            let goal = args.prompt.as_deref().context("--prompt is required: the crew's goal")?;
            let (paths, store) = open()?;
            let mut cfg = Config::load(&paths)?.crew;
            cfg.changes = args.changes.unwrap_or(cfg.changes);
            cfg.approvals = args.approvals.unwrap_or(cfg.approvals);
            let request = NewCrew {
                title: args.title.as_deref().unwrap_or("Crew"), goal, folder: &cwd, preset: &args.preset,
                extra: &args.track, bypass_confirmation: args.confirm_bypass.as_deref(),
            };
            let source = match mock {
                Some(script) => DriverSource::Mock(script),
                None => DriverSource::Real(Box::new(RealFactory)),
            };
            let live = matches!(source, DriverSource::Real(_));
            let requested = cfg.changes;
            let engine = engine::interruptible(|| {
                let engine = Engine::create(store, paths, cfg, source, request)?;
                if let Err(error) = super::changes::check_git_cancelled() {
                    engine.cancel_start()?;
                    return Err(error);
                }
                Ok(engine)
            })?;
            let id = engine.id().to_owned();
            if engine.changes() != requested { eprintln!("{}", engine::REVIEW_SNAPSHOTS); }
            let status = if live {
                println!("crew {id} started; Ctrl-C pauses it, `frag crew show {id}` shows it");
                engine::foreground(engine, Command::Run)?
            } else {
                engine::worker(engine, Command::Run)?
            };
            println!("{id}\t{status}");
        }
        CrewCmd::Run { id } => {
            let (paths, store) = open()?;
            let id = store.resolve_session(&id)?;
            let status = db::crew(&store.conn, &id)?.status;
            let engine = real_engine(store, paths, &id)?;
            // A rate-limit pause with a known reset resumes by itself: wait for it (or resume at once when it passed).
            let waiting = if status == "paused" { engine.next_resume() } else { None };
            let command = match status.as_str() {
                _ if waiting.is_some() => Command::Run,
                "paused" => Command::Resume,
                "stopped" => Command::Restart,
                // A waiting crew stays waiting; its engine takes the answer from the inbox. The role
                // process is gone, so the turn behind a pending permission is sent again after it.
                _ => Command::Run,
            };
            match waiting {
                Some(at) => println!("crew {id} paused by a rate limit, resumes at {}; Ctrl-C leaves it paused", engine::clock_text(at)),
                None if status == "done" => {}
                None => println!("crew {id} {status}, continuing with fresh seeded sessions; Ctrl-C pauses it"),
            }
            let status = engine::foreground(engine, command)?;
            println!("{id}\t{status}");
        }
        CrewCmd::Message { id, text } => act(&id, Command::Message(text.join(" ")), None)?,
        CrewCmd::Answer { id, request, text } => act(&id, Command::Answer(text.join(" ")), Some(request))?,
        CrewCmd::RunTasks { id, tasks } => act(&id, Command::RunTasks(tasks, None), None)?,
        CrewCmd::Approvals { id, mode, confirm } => act(&id, Command::Approvals(mode, confirm), None)?,
        CrewCmd::Pause { id } => act(&id, Command::Pause, None)?,
        CrewCmd::Resume { id } => act(&id, Command::Resume, None)?,
        CrewCmd::Stop { id } => act(&id, Command::Stop, None)?,
        CrewCmd::Undo { id, task, path, confirm } => act(&id, Command::Undo(task, path, confirm), None)?,
        CrewCmd::Finish { id, action, confirm } => act(&id, MockAction::Finish { action, confirm }.into(), None)?,
        CrewCmd::Mock { id, script: path, action } => {
            let script = script(&path)?;
            let (paths, store) = open()?;
            let id = store.resolve_session(&id)?;
            let engine = Engine::restore(store, paths, &id, script)?;
            let status = engine::worker(engine, action.into())?;
            println!("{id}\t{status}");
        }
        CrewCmd::Show { id } => {
            let (_, store) = open()?;
            let id = store.resolve_session(&id)?;
            let row = db::crew(&store.conn, &id)?;
            let tasks = db::tasks(&store.conn, &id)?;
            let session = store.session(&id)?;
            println!("{}", serde_json::to_string_pretty(&json!({
                "id":id, "title":session.title, "cwd":row.cwd, "status":row.status, "preset":row.preset,
                "approvals":row.approvals, "changes":row.changes, "roles":row.roles, "tasks":tasks,
                "runtime":runtime_summary(&row.runtime)?,
            }))?);
        }
        CrewCmd::Ls { all, json } => {
            let (_, store) = open()?;
            let crews = db::list(&store.conn, all)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&crews)?);
            } else {
                print!("{}", ls_text(&crews, crate::model::now_ms()));
            }
        }
        CrewCmd::Log { id, follow } => {
            let (_, store) = open()?;
            let id = store.resolve_session(&id)?;
            db::crew(&store.conn, &id)?;
            let mut out = std::io::stdout();
            if follow {
                follow_log(&store, &id, &mut out, std::time::Duration::from_millis(500))?;
            } else {
                print_events(&store, &id, 0, &mut out)?;
            }
        }
    }
    Ok(())
}

/// The runtime flags `frag crew show` prints: why a paused crew waits on git HEAD.
fn runtime_summary(runtime: &str) -> Result<serde_json::Value> {
    let runtime: serde_json::Value = serde_json::from_str(runtime)?;
    let flag = |key: &str| runtime[key].as_bool().unwrap_or(false);
    Ok(json!({"head_moved":flag("head_moved"), "head_rewritten":flag("head_rewritten")}))
}

#[cfg(test)]
mod tests {
    #[test]
    fn show_prints_head_flags() -> anyhow::Result<()> {
        let summary = super::runtime_summary(r#"{"head_moved":true,"head_rewritten":true,"queue":[]}"#)?;
        assert_eq!(summary, serde_json::json!({"head_moved":true,"head_rewritten":true}));
        assert_eq!(super::runtime_summary("{}")?["head_moved"], false);
        Ok(())
    }
}
