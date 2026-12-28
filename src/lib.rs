//! frag: session hub for AI coding agents (Claude Code, Codex, Antigravity, GitHub Copilot). See SPEC.md.

mod adapters;
mod cli;
mod completions;
mod config;
mod catalog;
pub mod crew;
mod curation;
mod doctor;
pub mod fs_safe;
pub mod git;
pub mod handoff;
mod herdr;
mod herdr_app;
mod homes;
pub mod host;
mod ingest;
mod launch;
mod live;
mod llm;
mod markers;
mod mcp;
mod memory;
mod model;
mod noise;
mod open;
mod private_start;
mod query_child;
mod reset;
mod reveal;
mod running;
mod settings;
mod setup;
mod store;
mod sync;
mod teammate;
mod trash;
mod tui;
mod usage;
mod workspace;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "frag", version, about = "Session hub for AI coding agents")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Work with crews: roles of several agents behind one Coordinator
    Crew {
        #[command(subcommand)]
        command: crew::cli::CrewCmd,
    },
    /// Work in Solo: one agent with a helper
    Solo {
        #[command(subcommand)]
        command: crew::cli::SoloCmd,
    },
    /// List sessions
    Ls {
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        /// Filter sessions by workspace (personal, remote workspace name, or all)
        #[arg(long)]
        workspace: Option<String>,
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
    /// Rename a session
    Rename { session: String, title: Vec<String> },
    /// Move a session to trash (frag records only unless --native)
    Rm {
        session: String,
        /// Also move the native transcript files (interactive confirmation)
        #[arg(long)]
        native: bool,
    },
    /// Open a session, or a new one, in an agent in this terminal
    Open {
        session: Option<String>,
        #[arg(long)]
        agent: String,
        /// The first message; it goes out with the handoff or the news
        #[arg(long, allow_hyphen_values = true)]
        message: Option<String>,
        /// Continue without what other agents did since
        #[arg(long)]
        no_news: bool,
        /// Keep a new session on this machine, also in a team's folder
        #[arg(long, conflicts_with = "session")]
        private: bool,
    },
    /// Move a segment into another session
    Attach { segment: String, session: String },
    /// Index native transcripts
    Index {
        /// Re-read every transcript from the start
        #[arg(long)]
        full: bool,
    },
    /// Bring older native sessions into frag
    Import {
        #[arg(long)]
        agent: Option<String>,
        /// List older sessions in the current folder
        #[arg(long, conflicts_with = "id")]
        list: bool,
        /// List older sessions from every folder
        #[arg(long, requires = "list")]
        all: bool,
        id: Option<String>,
    },
    /// MCP server over stdio for the agents: history, memory and project briefs
    Mcp {
        /// The tools of a crew's role; started by frag itself
        #[arg(long, hide = true)]
        crew: bool,
    },
    /// Show live subscription quotas and local usage stats for each agent
    Usage {
        /// Optional agent filter (claude | codex | agy)
        agent: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Shared memory index, search, capture, and maintenance
    Memory {
        #[command(subcommand)]
        cmd: MemoryCmd,
    },
    /// Manage remote team workspaces (join, ls, sync, rm)
    Workspace {
        #[command(subcommand)]
        cmd: WorkspaceCmd,
    },
    /// Share sessions with a team, list and continue those of teammates
    Session {
        #[command(subcommand)]
        cmd: SessionCmd,
    },
    /// Self-hosted frag-server deployment helpers
    Server {
        #[command(subcommand)]
        cmd: ServerCmd,
    },
    /// Check versions, formats, argument sizes and protected paths
    Doctor {
        #[arg(long)]
        protected: bool,
    },
    /// Start from zero: set the database aside, delete what earlier versions left (asks first)
    Reset {
        /// Only show what would be deleted
        #[arg(long, conflicts_with = "backup")]
        plan: bool,
        /// A copy of all that is deleted: frag's config folder as DIR/config, its data folder as DIR/data
        #[arg(long, value_name = "DIR")]
        backup: Option<PathBuf>,
    },
    /// Keep the index live (long-running)
    Watch,
    /// Register frag in the agents' own configs: shows each change and asks first
    Setup {
        /// Take back what setup added
        #[arg(long)]
        undo: bool,
    },
    /// Completion for zsh: commands, options, sessions, crews and workspaces
    Completions {
        shell: completions::Shell,
        /// Put it where zsh looks; asks before it changes .zshrc
        #[arg(long, conflicts_with = "uninstall")]
        install: bool,
        /// Take it back out
        #[arg(long)]
        uninstall: bool,
    },
    /// What can stand at the cursor; asked by the completion of the shell
    #[command(hide = true)]
    Complete {
        #[arg(last = true)]
        words: Vec<String>,
    },
    #[command(hide = true)]
    Aside { id: i64 },
    /// One running agent or crew; started by frag itself (`host::spawn`)
    #[command(hide = true)]
    Host {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        id: String,
        #[command(subcommand)]
        cmd: HostCmd,
    },
}

#[derive(Subcommand)]
enum HostCmd {
    /// Runs a command line in a terminal of its own
    Agent {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        link: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        native: Option<String>,
        #[arg(long)]
        rows: u16,
        #[arg(long)]
        cols: u16,
        /// Of the terminal that starts it: foreground, background, cursor
        #[arg(long, default_value = "")]
        colors: String,
        #[arg(last = true, required = true)]
        command: Vec<std::ffi::OsString>,
    },
    /// Runs a crew
    Crew { session: String },
    /// Shows it in a tab of herdr-app
    View {
        /// The terminal to go to when it ends
        #[arg(long)]
        back: Option<String>,
    },
}

#[derive(Subcommand)]
enum MemoryCmd {
    /// Search indexed memory notes
    Search {
        query: Vec<String>,
        #[arg(long, default_value = "auto")]
        scope: String,
        #[arg(long, default_value = "auto")]
        workspace: String,
        #[arg(long)]
        topic: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// List indexed memory notes
    Ls {
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        tier: Option<String>,
        #[arg(long)]
        stale: bool,
        #[arg(long)]
        json: bool,
    },
    /// Print a memory note's metadata and body
    Show { id: String },
    /// Publish a curated note (id, path, or .md file) to a remote workspace
    Publish {
        note: String,
        #[arg(long)]
        workspace: String,
        #[arg(long = "topic", value_delimiter = ',')]
        topic: Vec<String>,
        #[arg(long)]
        redact: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// List memory topics in a remote workspace or local cache
    Topics {
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Show structured topic brief (rules, decisions, gotchas, procedures, facts)
    Topic {
        slug: String,
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Capture session episodes and optionally extract curated notes via LLM
    Capture {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        llm: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        quiet: bool,
    },
    /// Deduplicate or LLM-consolidate active episodes into curated notes
    Consolidate {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        llm: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Evaluate retention decay (dry-run unless --apply is passed)
    Sweep {
        #[arg(long)]
        apply: bool,
    },
    /// Merge the older memory folders into ~/.agents/memory (report only unless --apply is passed)
    Merge {
        #[arg(long)]
        apply: bool,
    },
    /// Rebuild the memory SQLite FTS5 index from Markdown files
    Reindex,
    /// Print memory index statistics and broken wikilinks
    Stats,
}

#[derive(Subcommand)]
enum WorkspaceCmd {
    /// List configured remote workspaces
    Ls,
    /// Join a remote team workspace
    ///
    /// Asks for the token, or reads it from standard input.
    Join {
        url: String,
        #[arg(long)]
        workspace: String,
        #[arg(long, value_delimiter = ',')]
        topics: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        projects: Vec<String>,
        #[arg(long)]
        ca_cert: Option<PathBuf>,
        #[arg(long)]
        allow_insecure_http: bool,
    },
    /// Sync notes and shared session headers from remote workspaces
    Sync { name: Option<String> },
    /// Remove a remote workspace configuration and local cached data
    Rm { name: String },
    /// Sync shared workspace instructions and skills
    Assets {
        #[command(subcommand)]
        cmd: WorkspaceAssetsCmd,
    },
    /// View or update shared workspace instructions
    Instructions {
        #[command(subcommand)]
        cmd: WorkspaceInstructionsCmd,
    },
    /// List, upload, or delete shared workspace skills
    Skill {
        #[command(subcommand)]
        cmd: WorkspaceSkillCmd,
    },
}

#[derive(Subcommand)]
enum WorkspaceAssetsCmd {
    /// Sync workspace instructions and skills (conditional ETag)
    Sync { name: Option<String> },
}

#[derive(Subcommand)]
enum WorkspaceInstructionsCmd {
    /// Print synced workspace instructions
    Get {
        #[arg(long)]
        workspace: String,
    },
    /// Upload workspace instructions from a Markdown file
    Set {
        #[arg(long)]
        workspace: String,
        file: PathBuf,
    },
}

#[derive(Subcommand)]
enum WorkspaceSkillCmd {
    /// List synced workspace skills
    Ls {
        #[arg(long)]
        workspace: String,
    },
    /// Upload a local skill directory to a workspace
    Push {
        #[arg(long)]
        workspace: String,
        dir: PathBuf,
    },
    /// Remove a skill from a workspace
    Rm {
        #[arg(long)]
        workspace: String,
        name: String,
    },
}

#[derive(Subcommand)]
enum SessionCmd {
    /// Share a local session with a remote workspace; it is kept up to date
    Share {
        sid: String,
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        redact: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// List shared session snapshots in a remote workspace
    Ls {
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        topic: Option<String>,
    },
    /// Copy a teammate's session into a private one of your own; `frag open` continues it
    Pull {
        snap_id: String,
        #[arg(long)]
        workspace: String,
    },
}

#[derive(Subcommand)]
enum ServerCmd {
    /// Generate docker-compose.yml and 0600 .env for a self-hosted frag-server
    Init {
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        external_pg: bool,
    },
}

/// The whole program. Modules stay private, so the compiler reports code nothing reaches from here;
/// a module still being built is `pub` until something uses it.
/// The subcommand of a command line, such as "crew answer"; empty for the window.
fn command_name(mut matches: &clap::ArgMatches) -> String {
    let mut words = Vec::new();
    while let Some((word, below)) = matches.subcommand() {
        words.push(word);
        matches = below;
    }
    words.join(" ")
}

/// What a role of a crew may run: the commands that only read, and its own servers. The others speak
/// for the user.
fn role_may(command: &str) -> Result<()> {
    if crew::policy::FRAG_READS.contains(&command) || ["mcp", "index"].contains(&command) {
        return Ok(());
    }
    let shown = format!("frag {command}");
    bail!("an agent that works in frag cannot run `{}`: only the user can, in a terminal of their own", shown.trim_end())
}

pub fn run() -> Result<()> {
    // `frag ls | head` closes stdout early: exit quietly instead of panicking.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if info.to_string().contains("Broken pipe") {
            std::process::exit(0);
        }
        default_hook(info);
    }));
    let matches = Cli::command().get_matches();
    if std::env::var_os("FRAG_CREW").is_some_and(|v| !v.is_empty()) {
        role_may(&command_name(&matches))?;
    }
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    match cli.cmd {
        Some(Cmd::Crew { command }) => crew::cli::run(command),
        Some(Cmd::Solo { command }) => crew::cli::run_solo(command),
        Some(Cmd::Index { full }) => cli::index(full),
        Some(Cmd::Import { agent, list, all, id }) => {
            if !list && id.is_none() {
                let mut cli = Cli::command();
                cli.build(); // names the command "frag import"
                cli.find_subcommand_mut("import").expect("import command").print_help()?;
                println!();
                Ok(())
            } else {
                cli::import(agent.as_deref(), all, id.as_deref())
            }
        }
        Some(Cmd::Ls { agent, cwd, workspace, all, json }) => cli::ls(agent, cwd, workspace, all, json),
        Some(Cmd::Search { query, session, all, json }) => cli::search(query, session, all, json),
        Some(Cmd::Show { session, turns, tools }) => cli::show(session, turns, tools),
        Some(Cmd::Archive { session }) => cli::set_status(session, "archived"),
        Some(Cmd::Reopen { session }) => cli::reopen(session),
        Some(Cmd::Rename { session, title }) => cli::rename(session, title.join(" ")),
        Some(Cmd::Rm { session, native }) => cli::rm(session, native),
        Some(Cmd::Usage { agent, json }) => cli::usage(agent, json),
        Some(Cmd::Memory { cmd }) => match cmd {
            MemoryCmd::Search { query, scope, workspace, topic, kind, all, json } => {
                cli::memory_search(query, scope, workspace, topic, kind, all, json)
            }
            MemoryCmd::Ls { scope, tier, stale, json } => cli::memory_ls(scope, tier, stale, json),
            MemoryCmd::Show { id } => cli::memory_show(id),
            MemoryCmd::Publish { note, workspace, topic, redact, dry_run } => {
                cli::memory_publish(note, workspace, topic, redact, dry_run)
            }
            MemoryCmd::Topics { workspace } => cli::memory_topics(workspace),
            MemoryCmd::Topic { slug, workspace } => cli::memory_topic(slug, workspace),
            MemoryCmd::Capture { session, all, llm, dry_run, quiet } => cli::memory_capture(session, all, llm, dry_run, quiet),
            MemoryCmd::Consolidate { project, llm, dry_run } => cli::memory_consolidate(project, llm, dry_run),
            MemoryCmd::Sweep { apply } => cli::memory_sweep(apply),
            MemoryCmd::Merge { apply } => cli::memory_merge(apply),
            MemoryCmd::Reindex => cli::memory_reindex(),
            MemoryCmd::Stats => cli::memory_stats(),
        },
        Some(Cmd::Workspace { cmd }) => match cmd {
            WorkspaceCmd::Ls => cli::workspace_ls(),
            WorkspaceCmd::Join {
                url,
                workspace,
                topics,
                projects,
                ca_cert,
                allow_insecure_http,
            } => cli::workspace_join(url, workspace, topics, projects, ca_cert, allow_insecure_http),
            WorkspaceCmd::Sync { name } => cli::workspace_sync(name),
            WorkspaceCmd::Rm { name } => cli::workspace_rm(name),
            WorkspaceCmd::Assets { cmd } => match cmd {
                WorkspaceAssetsCmd::Sync { name } => cli::workspace_assets_sync(name),
            },
            WorkspaceCmd::Instructions { cmd } => match cmd {
                WorkspaceInstructionsCmd::Get { workspace } => cli::workspace_instructions_get(workspace),
                WorkspaceInstructionsCmd::Set { workspace, file } => cli::workspace_instructions_set(workspace, file),
            },
            WorkspaceCmd::Skill { cmd } => match cmd {
                WorkspaceSkillCmd::Ls { workspace } => cli::workspace_skill_ls(workspace),
                WorkspaceSkillCmd::Push { workspace, dir } => cli::workspace_skill_push(workspace, dir),
                WorkspaceSkillCmd::Rm { workspace, name } => cli::workspace_skill_rm(workspace, name),
            },
        },
        Some(Cmd::Session { cmd }) => match cmd {
            SessionCmd::Share { sid, workspace, redact, dry_run } => {
                cli::session_share(workspace::ShareSessionOpts {
                    session: sid, workspace, redact, dry_run,
                })
            }
            SessionCmd::Ls { workspace, topic } => cli::session_ls(workspace, topic),
            SessionCmd::Pull { snap_id, workspace } => cli::session_pull(snap_id, workspace),
        },
        Some(Cmd::Server { cmd }) => match cmd {
            ServerCmd::Init { dir, external_pg } => cli::server_init(dir, external_pg),
        },
        Some(Cmd::Doctor { protected }) => doctor::run(protected),
        Some(Cmd::Reset { plan, backup }) => reset::cmd(plan, backup.as_deref()),
        Some(Cmd::Watch) => cli::watch(),
        Some(Cmd::Setup { undo }) => setup::cmd(undo),
        Some(Cmd::Completions { shell, install, uninstall }) => completions::run(shell, install, uninstall),
        Some(Cmd::Complete { words }) => completions::complete(Cli::command(), &words),
        Some(Cmd::Aside { id }) => crew::aside::run(&config::Paths::from_env()?, id),
        Some(Cmd::Host { dir, id, cmd }) => match cmd {
            HostCmd::Agent { session, link, agent, native, rows, cols, colors, command } => {
                let agent = agent.map(|a| model::AgentKind::parse(&a).with_context(|| format!("unknown agent '{a}'"))).transpose()?;
                let colors = host::Colors::from_arg(&colors);
                let run = host::agent::AgentRun { session, link, agent, native, rows, cols, colors, command };
                host::agent::handle_stop_signal()?;
                host::agent::run(&config::Paths::from_env()?, &dir, &id, run)
            }
            HostCmd::View { back } => cli::view(&dir, &id, back.as_deref()),
            HostCmd::Crew { session } => {
                host::agent::handle_stop_signal()?;
                host::crew::run(&config::Paths::from_env()?, &dir, &id, &session)
            }
        },
        Some(Cmd::Attach { segment, session }) => cli::attach(segment, session),
        Some(Cmd::Open { session, agent, message, no_news, private }) => cli::open(session, agent, message, !no_news, private),
        None => tui::run(None),
        Some(Cmd::Mcp { crew }) => mcp::serve(crew),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_memory_subcommands_and_defaults() {
        let cli = Cli::try_parse_from(["frag", "memory", "search", "auth", "bug"]).unwrap();
        match cli.cmd {
            Some(Cmd::Memory { cmd: MemoryCmd::Search { query, scope, workspace, topic, kind, all, json } }) => {
                assert_eq!(query, vec!["auth", "bug"]);
                assert_eq!(scope, "auto");
                assert_eq!(workspace, "auto");
                assert!(topic.is_none());
                assert!(kind.is_none());
                assert!(!all);
                assert!(!json);
            }
            _ => panic!("expected Memory Search"),
        }

        let cli = Cli::try_parse_from(["frag", "memory", "sweep"]).unwrap();
        match cli.cmd {
            Some(Cmd::Memory { cmd: MemoryCmd::Sweep { apply } }) => assert!(!apply),
            _ => panic!("expected Memory Sweep"),
        }

        let cli = Cli::try_parse_from(["frag", "memory", "sweep", "--apply"]).unwrap();
        match cli.cmd {
            Some(Cmd::Memory { cmd: MemoryCmd::Sweep { apply } }) => assert!(apply),
            _ => panic!("expected Memory Sweep --apply"),
        }

        let cli = Cli::try_parse_from(["frag", "memory", "capture", "--session", "abc", "--llm", "--quiet"]).unwrap();
        match cli.cmd {
            Some(Cmd::Memory { cmd: MemoryCmd::Capture { session, all, llm, dry_run, quiet } }) => {
                assert_eq!(session.as_deref(), Some("abc"));
                assert!(!all);
                assert!(llm);
                assert!(!dry_run);
                assert!(quiet);
            }
            _ => panic!("expected Memory Capture"),
        }
    }

    #[test]
    fn parses_open() {
        let cli = Cli::try_parse_from(["frag", "open", "--agent", "codex", "--message", "--help me", "--no-news"]).unwrap();
        match cli.cmd {
            Some(Cmd::Open { session: None, agent, message, no_news: true, private: false }) => {
                assert_eq!((agent.as_str(), message.as_deref()), ("codex", Some("--help me")));
            }
            _ => panic!("expected Open"),
        }
        assert!(Cli::try_parse_from(["frag", "open", "abc"]).is_err(), "the agent is required");
        assert!(matches!(Cli::try_parse_from(["frag", "open", "--agent", "codex", "--private"]).unwrap().cmd, Some(Cmd::Open { private: true, .. })));
        assert!(Cli::try_parse_from(["frag", "open", "abc", "--agent", "codex", "--private"]).is_err(), "only a new session");
    }

    #[test]
    fn parses_workspace_session_publish_and_server_commands() {
        let cli = Cli::try_parse_from([
            "frag",
            "workspace",
            "join",
            "https://frag.example.com",
            "--workspace",
            "acme",
            "--topics",
            "auth,deploy",
            "--projects",
            "api",
            "--ca-cert",
            "/tmp/ca.pem",
            "--allow-insecure-http",
        ])
        .unwrap();
        match cli.cmd {
            Some(Cmd::Workspace {
                cmd:
                    WorkspaceCmd::Join {
                        url,
                        workspace,
                        topics,
                        projects,
                        ca_cert,
                        allow_insecure_http,
                    },
            }) => {
                assert_eq!(url, "https://frag.example.com");
                assert_eq!(workspace, "acme");
                assert_eq!(topics, vec!["auth", "deploy"]);
                assert_eq!(projects, vec!["api"]);
                assert_eq!(ca_cert.as_deref(), Some(std::path::Path::new("/tmp/ca.pem")));
                assert!(allow_insecure_http);
            }
            _ => panic!("expected Workspace Join"),
        }
        assert!(Cli::try_parse_from(["frag", "workspace", "join", "https://x", "--workspace", "acme", "--token", "t"]).is_err(),
            "every user of the machine can read a command line");

        let cli = Cli::try_parse_from([
            "frag",
            "memory",
            "publish",
            "note-123",
            "--workspace",
            "acme",
            "--topic",
            "auth",
            "--redact",
            "--dry-run",
        ])
        .unwrap();
        match cli.cmd {
            Some(Cmd::Memory {
                cmd:
                    MemoryCmd::Publish {
                        note,
                        workspace,
                        topic,
                        redact,
                        dry_run,
                    },
            }) => {
                assert_eq!(note, "note-123");
                assert_eq!(workspace, "acme");
                assert_eq!(topic, vec!["auth"]);
                assert!(redact);
                assert!(dry_run);
            }
            _ => panic!("expected Memory Publish"),
        }

        let cli = Cli::try_parse_from([
            "frag",
            "session",
            "share",
            "sess-1",
            "--workspace",
            "acme",
            "--redact",
            "--dry-run",
        ])
        .unwrap();
        match cli.cmd {
            Some(Cmd::Session {
                cmd:
                    SessionCmd::Share {
                        sid,
                        workspace,
                        redact,
                        dry_run,
                    },
            }) => {
                assert_eq!(sid, "sess-1");
                assert_eq!(workspace, "acme");
                assert!(redact);
                assert!(dry_run);
            }
            _ => panic!("expected Session Share"),
        }

        let cli = Cli::try_parse_from([
            "frag",
            "session",
            "pull",
            "snap-9",
            "--workspace",
            "acme",
        ])
        .unwrap();
        match cli.cmd {
            Some(Cmd::Session {
                cmd: SessionCmd::Pull { snap_id, workspace },
            }) => {
                assert_eq!(snap_id, "snap-9");
                assert_eq!(workspace, "acme");
            }
            _ => panic!("expected Session Pull"),
        }

        let cli = Cli::try_parse_from([
            "frag",
            "server",
            "init",
            "--dir",
            "/opt/frag-srv",
            "--external-pg",
        ])
        .unwrap();
        match cli.cmd {
            Some(Cmd::Server {
                cmd: ServerCmd::Init { dir, external_pg },
            }) => {
                assert_eq!(dir.as_deref(), Some(std::path::Path::new("/opt/frag-srv")));
                assert!(external_pg);
            }
            _ => panic!("expected Server Init"),
        }
    }

    #[test]
    fn parses_task4_workspace_ls_mcp_and_asset_commands() {
        let cli = Cli::try_parse_from(["frag", "ls", "--workspace", "team-a"]).unwrap();
        match cli.cmd {
            Some(Cmd::Ls { workspace, .. }) => assert_eq!(workspace.as_deref(), Some("team-a")),
            _ => panic!("expected Ls"),
        }

        assert!(matches!(Cli::try_parse_from(["frag", "mcp"]).unwrap().cmd, Some(Cmd::Mcp { crew: false })));
        assert!(matches!(Cli::try_parse_from(["frag", "mcp", "--crew"]).unwrap().cmd, Some(Cmd::Mcp { crew: true })));

        let cli = Cli::try_parse_from(["frag", "workspace", "assets", "sync", "team-a"]).unwrap();
        match cli.cmd {
            Some(Cmd::Workspace { cmd: WorkspaceCmd::Assets { cmd: WorkspaceAssetsCmd::Sync { name } } }) => {
                assert_eq!(name.as_deref(), Some("team-a"));
            }
            _ => panic!("expected Workspace Assets Sync"),
        }

        let cli = Cli::try_parse_from(["frag", "workspace", "instructions", "get", "--workspace", "team-a"]).unwrap();
        match cli.cmd {
            Some(Cmd::Workspace { cmd: WorkspaceCmd::Instructions { cmd: WorkspaceInstructionsCmd::Get { workspace } } }) => {
                assert_eq!(workspace, "team-a");
            }
            _ => panic!("expected Workspace Instructions Get"),
        }

        let cli = Cli::try_parse_from([
            "frag",
            "workspace",
            "instructions",
            "set",
            "--workspace",
            "team-a",
            "/tmp/team.md",
        ])
        .unwrap();
        match cli.cmd {
            Some(Cmd::Workspace { cmd: WorkspaceCmd::Instructions { cmd: WorkspaceInstructionsCmd::Set { workspace, file } } }) => {
                assert_eq!(workspace, "team-a");
                assert_eq!(file, PathBuf::from("/tmp/team.md"));
            }
            _ => panic!("expected Workspace Instructions Set"),
        }

        let cli = Cli::try_parse_from(["frag", "workspace", "skill", "ls", "--workspace", "team-a"]).unwrap();
        match cli.cmd {
            Some(Cmd::Workspace { cmd: WorkspaceCmd::Skill { cmd: WorkspaceSkillCmd::Ls { workspace } } }) => {
                assert_eq!(workspace, "team-a");
            }
            _ => panic!("expected Workspace Skill Ls"),
        }

        let cli = Cli::try_parse_from(["frag", "workspace", "skill", "push", "--workspace", "team-a", "/tmp/my-skill"]).unwrap();
        match cli.cmd {
            Some(Cmd::Workspace { cmd: WorkspaceCmd::Skill { cmd: WorkspaceSkillCmd::Push { workspace, dir } } }) => {
                assert_eq!(workspace, "team-a");
                assert_eq!(dir, PathBuf::from("/tmp/my-skill"));
            }
            _ => panic!("expected Workspace Skill Push"),
        }

        let cli = Cli::try_parse_from(["frag", "workspace", "skill", "rm", "--workspace", "team-a", "my-skill"]).unwrap();
        match cli.cmd {
            Some(Cmd::Workspace { cmd: WorkspaceCmd::Skill { cmd: WorkspaceSkillCmd::Rm { workspace, name } } }) => {
                assert_eq!(workspace, "team-a");
                assert_eq!(name, "my-skill");
            }
            _ => panic!("expected Workspace Skill Rm"),
        }
    }
}
