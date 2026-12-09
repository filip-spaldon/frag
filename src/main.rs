//! frag: session hub for AI coding agents (Claude Code, Codex, Antigravity). See SPEC.md.

mod adapters;
mod bg;
mod cli;
mod config;
mod curation;
mod detach;
mod doctor;
mod env;
mod ingest;
mod launch;
mod markers;
mod mcp;
mod memory;
mod model;
mod noise;
mod pty;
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
mod usage;
mod workspace;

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
        /// Target workspace (personal or configured remote workspace name)
        #[arg(long, default_value = "personal")]
        workspace: String,
        /// Live sharing mode for remote workspaces (rw | ro | private)
        #[arg(long)]
        share: Option<String>,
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
        /// native | seeded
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
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Show live subscription quotas and local usage stats for each agent
    Usage {
        /// Optional agent filter (claude | codex | agy)
        agent: Option<String>,
        /// Use cached quotas without querying live endpoints
        #[arg(long)]
        cached: bool,
        #[arg(long)]
        json: bool,
    },
    /// Regenerate per-launch artifacts from ~/.config/frag
    Render,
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
    /// Share, pull, lock, and push collaborative team sessions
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
    Join {
        url: String,
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        token: String,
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
    /// Share a local session snapshot to a remote workspace
    Share {
        sid: String,
        #[arg(long)]
        workspace: String,
        #[arg(long, default_value = "ro")]
        mode: String,
        #[arg(long = "topic", value_delimiter = ',')]
        topic: Vec<String>,
        #[arg(long)]
        include_tools: bool,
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
    /// Pull a remote shared session snapshot into a local resumable session
    Pull {
        snap_id: String,
        #[arg(long)]
        workspace: String,
    },
    /// Acquire or renew an exclusive lock lease on a shared rw session
    Lock {
        snap_id: String,
        #[arg(long)]
        workspace: String,
        #[arg(long, default_value_t = 900)]
        ttl: u64,
    },
    /// Release a lock lease on a shared rw session
    Unlock {
        snap_id: String,
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        force: bool,
    },
    /// Push updated turns from a locked local session back to a shared rw session (or recover a secret_blocked first push)
    Push {
        snap_id: String,
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        redact: bool,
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
        Some(Cmd::Ls { agent, cwd, workspace, all, json }) => cli::ls(agent, cwd, workspace, all, json),
        Some(Cmd::Search { query, session, all, json }) => cli::search(query, session, all, json),
        Some(Cmd::Show { session, turns, tools }) => cli::show(session, turns, tools),
        Some(Cmd::Archive { session }) => cli::set_status(session, "archived"),
        Some(Cmd::Reopen { session }) => cli::reopen(session),
        Some(Cmd::Rename { session, title }) => cli::rename(session, title.join(" ")),
        Some(Cmd::New { agent, model, effort, cwd, title, print, workspace, share }) => {
            cli::new(agent, model, effort, cwd, title, print, workspace, share)
        }
        Some(Cmd::Resume { session, agent, model, effort, mode, print, dry_run, budget }) => {
            cli::resume(session, agent, model, effort, mode, print, dry_run, budget)
        }
        Some(Cmd::Rm { session, native }) => cli::rm(session, native),
        Some(Cmd::Usage { agent, cached, json }) => cli::usage(agent, cached, json),
        Some(Cmd::Render) => cli::render_cmd(),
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
            MemoryCmd::Reindex => cli::memory_reindex(),
            MemoryCmd::Stats => cli::memory_stats(),
        },
        Some(Cmd::Workspace { cmd }) => match cmd {
            WorkspaceCmd::Ls => cli::workspace_ls(),
            WorkspaceCmd::Join {
                url,
                workspace,
                token,
                topics,
                projects,
                ca_cert,
                allow_insecure_http,
            } => cli::workspace_join(url, workspace, token, topics, projects, ca_cert, allow_insecure_http),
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
            SessionCmd::Share { sid, workspace, mode, topic, include_tools, redact, dry_run } => {
                cli::session_share(sid, workspace, mode, topic, include_tools, redact, dry_run)
            }
            SessionCmd::Ls { workspace, topic } => cli::session_ls(workspace, topic),
            SessionCmd::Pull { snap_id, workspace } => cli::session_pull(snap_id, workspace),
            SessionCmd::Lock { snap_id, workspace, ttl } => cli::session_lock(snap_id, workspace, ttl),
            SessionCmd::Unlock { snap_id, workspace, force } => cli::session_unlock(snap_id, workspace, force),
            SessionCmd::Push { snap_id, workspace, session, redact } => {
                cli::session_push(snap_id, workspace, session, redact)
            }
        },
        Some(Cmd::Server { cmd }) => match cmd {
            ServerCmd::Init { dir, external_pg } => cli::server_init(dir, external_pg),
        },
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
        Some(Cmd::Mcp { session, workspace }) => mcp::serve(session, workspace),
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
    fn parses_workspace_session_publish_and_server_commands() {
        let cli = Cli::try_parse_from([
            "frag",
            "workspace",
            "join",
            "https://frag.example.com",
            "--workspace",
            "acme",
            "--token",
            "frag_ws_abc",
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
                        token,
                        topics,
                        projects,
                        ca_cert,
                        allow_insecure_http,
                    },
            }) => {
                assert_eq!(url, "https://frag.example.com");
                assert_eq!(workspace, "acme");
                assert_eq!(token, "frag_ws_abc");
                assert_eq!(topics, vec!["auth", "deploy"]);
                assert_eq!(projects, vec!["api"]);
                assert_eq!(ca_cert.as_deref(), Some(std::path::Path::new("/tmp/ca.pem")));
                assert!(allow_insecure_http);
            }
            _ => panic!("expected Workspace Join"),
        }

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
            "--mode",
            "rw",
            "--topic",
            "deploy",
            "--include-tools",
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
                        mode,
                        topic,
                        include_tools,
                        redact,
                        dry_run,
                    },
            }) => {
                assert_eq!(sid, "sess-1");
                assert_eq!(workspace, "acme");
                assert_eq!(mode, "rw");
                assert_eq!(topic, vec!["deploy"]);
                assert!(include_tools);
                assert!(redact);
                assert!(dry_run);
            }
            _ => panic!("expected Session Share"),
        }

        let cli = Cli::try_parse_from([
            "frag",
            "session",
            "lock",
            "snap-9",
            "--workspace",
            "acme",
            "--ttl",
            "300",
        ])
        .unwrap();
        match cli.cmd {
            Some(Cmd::Session {
                cmd: SessionCmd::Lock { snap_id, workspace, ttl },
            }) => {
                assert_eq!(snap_id, "snap-9");
                assert_eq!(workspace, "acme");
                assert_eq!(ttl, 300);
            }
            _ => panic!("expected Session Lock"),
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
    fn parses_task4_workspace_new_ls_mcp_and_asset_commands() {
        let cli = Cli::try_parse_from(["frag", "new", "--workspace", "team-a", "--share", "rw"]).unwrap();
        match cli.cmd {
            Some(Cmd::New { workspace, share, .. }) => {
                assert_eq!(workspace, "team-a");
                assert_eq!(share.as_deref(), Some("rw"));
            }
            _ => panic!("expected New"),
        }

        let cli = Cli::try_parse_from(["frag", "new"]).unwrap();
        match cli.cmd {
            Some(Cmd::New { workspace, share, .. }) => {
                assert_eq!(workspace, "personal");
                assert!(share.is_none());
            }
            _ => panic!("expected New default"),
        }

        let cli = Cli::try_parse_from(["frag", "ls", "--workspace", "team-a"]).unwrap();
        match cli.cmd {
            Some(Cmd::Ls { workspace, .. }) => assert_eq!(workspace.as_deref(), Some("team-a")),
            _ => panic!("expected Ls"),
        }

        let cli = Cli::try_parse_from(["frag", "mcp", "--session", "s1", "--workspace", "team-a"]).unwrap();
        match cli.cmd {
            Some(Cmd::Mcp { session, workspace }) => {
                assert_eq!(session.as_deref(), Some("s1"));
                assert_eq!(workspace.as_deref(), Some("team-a"));
            }
            _ => panic!("expected Mcp"),
        }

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
