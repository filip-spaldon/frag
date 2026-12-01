//! frag: session hub for AI coding agents (Claude Code, Codex, Antigravity). See SPEC.md.

mod adapters;
mod cli;
mod config;
mod curation;
mod doctor;
mod env;
mod ingest;
mod launch;
mod markers;
mod mcp;
mod model;
mod noise;
mod render;
mod settings;
mod setup;
mod standing;
mod store;
mod summary;
mod transfer;
mod transfer_run;
mod trash;
mod tui;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "frag", version, about = "Session hub for AI coding agents")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start a new session
    New {
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        title: Option<String>,
        /// Non-interactive: send this prompt, print the reply, exit
        #[arg(long)]
        print: Option<String>,
    },
    /// Continue a session, optionally in another agent
    Resume {
        session: String,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        /// auto | native | seeded
        #[arg(long)]
        mode: Option<String>,
        /// Non-interactive: send this prompt, print the reply, exit
        #[arg(long)]
        print: Option<String>,
        /// Show the transfer preview and exit
        #[arg(long)]
        dry_run: bool,
        /// Max tokens of the transferred context (overrides transfer.max_tokens for this run)
        #[arg(long)]
        budget: Option<u64>,
    },
    /// List sessions
    Ls {
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        /// Include archived sessions and sessions hidden as noise (subagents, one-shot runs, ...)
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Full-text search over all sessions
    Search {
        query: Vec<String>,
        #[arg(long)]
        session: Option<String>,
        /// Include sessions hidden as noise
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Print a session's dialog
    Show {
        session: String,
        /// Turn or range, e.g. 5 or 10-20
        #[arg(long)]
        turns: Option<String>,
        /// Include tool calls and outputs
        #[arg(long)]
        tools: bool,
    },
    /// Archive a session
    Archive { session: String },
    /// Reopen an archived or trashed session
    Reopen { session: String },
    /// Move a session to trash (frag records only unless --native)
    Rm {
        session: String,
        /// Also move the native transcript files (interactive confirmation)
        #[arg(long)]
        native: bool,
    },
    /// Move a segment into another session
    Attach { segment: String, session: String },
    /// Index native transcripts
    Index {
        /// Re-read every transcript from the start
        #[arg(long)]
        full: bool,
    },
    /// MCP server over stdio (spawned by launched agents)
    Mcp {
        #[arg(long)]
        session: Option<String>,
    },
    /// Regenerate per-launch artifacts from ~/.config/frag
    Render,
    /// Check versions, formats, argument sizes and protected paths
    Doctor {
        #[arg(long)]
        protected: bool,
    },
    /// Keep the index live (long-running)
    Watch,
    /// Choose the agents frag runs and copy from your own agents (skills, settings, sessions, ...)
    Setup {
        /// Agents, comma-separated: claude,codex,agy
        #[arg(long)]
        agents: Option<String>,
        /// What to copy: all, none, or a list of instructions,skills,subagents,memory,mcp,settings,sessions
        #[arg(long)]
        copy: Option<String>,
        /// Do not ask; defaults for anything not given
        #[arg(long)]
        yes: bool,
    },
    /// Log in to frag's home of an agent (its own login; yours stays as it is); without an agent,
    /// choose from a list
    Login { agent: Option<String> },
    /// Claude Code in frag's home: a new frag session here, or `frag claude <args>` passed through
    #[command(disable_help_flag = true)]
    Claude {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Google Antigravity CLI in frag's home, or `frag agy <args>` passed through
    #[command(disable_help_flag = true)]
    Agy {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Codex in frag's home: a new frag session here, or `frag codex <args>` passed through
    #[command(disable_help_flag = true)]
    Codex {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

fn main() -> Result<()> {
    // `frag ls | head` closes stdout early: exit quietly instead of panicking.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if info.to_string().contains("Broken pipe") {
            std::process::exit(0);
        }
        default_hook(info);
    }));
    let cli = Cli::parse();
    match cli.cmd {
        Some(Cmd::Index { full }) => cli::index(full),
        Some(Cmd::Ls { agent, cwd, all, json }) => cli::ls(agent, cwd, all, json),
        Some(Cmd::Search { query, session, all, json }) => cli::search(query, session, all, json),
        Some(Cmd::Show { session, turns, tools }) => cli::show(session, turns, tools),
        Some(Cmd::Archive { session }) => cli::set_status(session, "archived"),
        Some(Cmd::Reopen { session }) => cli::reopen(session),
        Some(Cmd::New { agent, model, effort, cwd, title, print }) => cli::new(agent, model, effort, cwd, title, print),
        Some(Cmd::Resume { session, agent, model, effort, mode, print, dry_run, budget }) => {
            cli::resume(session, agent, model, effort, mode, print, dry_run, budget)
        }
        Some(Cmd::Rm { session, native }) => cli::rm(session, native),
        Some(Cmd::Render) => cli::render_cmd(),
        Some(Cmd::Doctor { protected }) => doctor::run(protected),
        Some(Cmd::Watch) => cli::watch(),
        Some(Cmd::Setup { agents, copy, yes }) => setup::cmd(agents, copy, yes),
        Some(Cmd::Login { agent: Some(agent) }) => {
            let paths = config::Paths::from_env()?;
            setup::login(&paths, model::AgentKind::parse(&agent).with_context(|| format!("unknown agent '{agent}'"))?)
        }
        Some(Cmd::Login { agent: None }) => setup::login_menu(),
        Some(Cmd::Claude { args }) => setup::run_agent(model::AgentKind::Claude, args),
        Some(Cmd::Agy { args }) => setup::run_agent(model::AgentKind::Agy, args),
        Some(Cmd::Codex { args }) => setup::run_agent(model::AgentKind::Codex, args),
        Some(Cmd::Attach { segment, session }) => cli::attach(segment, session),
        None => tui::run(),
        Some(Cmd::Mcp { session }) => mcp::serve(session),
    }
}
