use super::changes::EndAction;
use super::db;
use super::driver::mock::Script;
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
    /// Show a crew's current state and tasks
    Show { id: String },
    /// Show the crew's event log
    Log { id: String },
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

fn script(path: &Path) -> Result<Script> {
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

pub fn run(command: CrewCmd) -> Result<()> {
    match command {
        CrewCmd::New(args) => {
            if args.driver.as_deref() != Some("mock") {
                bail!("Real Crew drivers arrive in Phase 2b. Phase 2a uses scripted mock fixtures.");
            }
            let script = script(args.script.as_deref().context("--script is required for MockDriver")?)?;
            let cwd = args.cwd.as_deref().context("--cwd is required for MockDriver")?;
            let goal = args.prompt.as_deref().context("--prompt is required for MockDriver")?;
            let (paths, store) = open()?;
            let mut cfg = Config::load(&paths)?.crew;
            cfg.changes = args.changes.unwrap_or(cfg.changes);
            cfg.approvals = args.approvals.unwrap_or(cfg.approvals);
            let engine = Engine::create(store, paths, cfg, script, NewCrew {
                title: args.title.as_deref().unwrap_or("Crew"), goal, folder: cwd, preset: &args.preset,
                extra: &args.track, bypass_confirmation: args.confirm_bypass.as_deref(),
            })?;
            let id = engine.id().to_owned();
            let status = engine::worker(engine, Command::Run)?;
            println!("{id}\t{status}");
        }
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
            }))?);
        }
        CrewCmd::Log { id } => {
            let (_, store) = open()?;
            let id = store.resolve_session(&id)?;
            db::crew(&store.conn, &id)?;
            for event in db::events(&store.conn, &id)? {
                println!("{}", serde_json::to_string(&event)?);
            }
        }
    }
    Ok(())
}
