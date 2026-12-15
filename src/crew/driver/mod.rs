mod agy;
pub mod catalog;
mod claude;
mod codex;
pub mod mock;
pub mod process;
mod rpc;

pub(super) use codex::patch_counts;
use super::config::RoleConfig;
use super::model::{Access, Approvals, ContextUsage, Role};
use crate::adapters::HeadlessRequest;
use crate::config::{Config, Paths};
use crate::model::AgentKind;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;
use std::path::Path;
use std::time::{Duration, Instant};

pub type RequestId = String;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PatchKind {
    Add,
    Delete,
    Update,
    Move { destination: String },
}

/// A structured single-file edit from a provider's permission protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKind {
    /// Reading or searching files/directories (no writes).
    Read,
    /// Running a shell command.
    Command,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PermissionEdit {
    pub tool: String,
    pub patch: Option<String>,
    #[serde(default)]
    pub kind: Option<PatchKind>,
    #[serde(default)]
    pub text_edit: Option<TextEdit>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TextEdit {
    pub old: String,
    pub new: String,
}

#[derive(Clone, Debug)]
pub struct TurnInput {
    pub role: Role,
    pub text: String,
    pub images: Vec<std::path::PathBuf>,
    pub output_schema: Option<Value>,
    pub native_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    #[cfg_attr(not(test), allow(dead_code))] // Crew routes text answers through the next assignment.
    Text(String),
    Permission(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    Now,
    NextTurn,
}

pub trait Driver: Send {
    fn send(&mut self, turn: TurnInput) -> Result<()>;
    #[allow(dead_code)] // Steering has no CLI entry point yet.
    fn steer(&mut self, text: &str) -> Result<bool>;
    fn interrupt(&mut self) -> Result<()>;
    /// Native operation associated with a pending host approval, before answer consumes it.
    fn edit_tool_id(&self, _request: &str) -> Option<&str> { None }
    fn answer(&mut self, id: RequestId, answer: Answer) -> Result<()>;
    fn set_approvals(&mut self, _: Approvals) -> Result<()> {
        anyhow::bail!("approval changes require a fresh process")
    }
    fn set_model(&mut self, model: &str, effort: Option<&str>) -> Result<Applied>;
    fn native_id(&self) -> Option<&str>;
    fn poll(&mut self) -> Result<Option<DriverEvent>>;
    fn skip_fixture_event(&mut self) -> Result<bool> { Ok(false) }
    fn shutdown(self: Box<Self>) -> Result<()>;
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum DriverEvent {
    Ready { native_id: String, model: String },
    TextDelta(String),
    Message(String),
    Thinking(String),
    ToolStart { id: String, parent: Option<String>, name: String, summary: String },
    ToolEnd { id: String, ok: bool, summary: String },
    ToolOutputDelta { id: String, text: String },
    SubagentStart { id: String, parent: String, name: String, model: Option<String> },
    SubagentEnd { id: String, tokens: u64, summary: String },
    FileChange { #[serde(default)] tool_id: Option<String>, path: String, added: u32, removed: u32, patch: Option<String>, #[serde(default)] kind: Option<PatchKind> },
    Question { id: RequestId, text: String, options: Vec<String> },
    /// Tokens since the last report. `input` is new input only, without cache reads: agents send the
    /// whole cached prompt again with every model call. `ContextUsage` includes the cache.
    Usage { input: Option<u64>, cache_read: Option<u64>, output: Option<u64> },
    ContextUsage(Option<ContextUsage>),
    Cost { usd: f64 },
    RateLimited { resets_at: Option<i64> },
    TurnDone { text: String, structured: Option<Value> },
    Exited { code: Option<i32>, error: Option<String> },
    // MockDriver passes structured tool calls through the same inbox as MCP.
    ToolCall { name: String, arguments: Value },
    MockWrite { path: String, text: String },
    SleepMs { ms: u64 },
    Permission { id: RequestId, description: String, path: Option<String>, #[serde(default)] edit: Option<PermissionEdit>,
        #[serde(default)] scope_unknown: bool, #[serde(default)] kind: Option<PermissionKind> },
    PermissionCancelled { id: RequestId },
}

pub struct BuildContext<'a> {
    pub paths: &'a Paths,
    pub cwd: &'a Path,
    pub crew: &'a str,
    pub frag_session: &'a str,
    pub driver_id: &'a str,
    pub instructions: &'a str,
    /// The role's native session to continue; a driver that cannot do it fails and the engine seeds a new one.
    pub resume: Option<&'a str>,
}

const START_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_TIMEOUT: Duration = Duration::from_millis(500);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(250);

fn control_read(child: &mut process::JsonChild, deadline: Instant) -> Option<process::Item> {
    loop {
        if super::engine::INTERRUPT.load(std::sync::atomic::Ordering::Relaxed) { return None; }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() { return None; }
        if let Some(item) = child.poll_timeout(left.min(Duration::from_millis(25))) { return Some(item); }
    }
}

fn child_event(item: process::Item) -> DriverEvent {
    match item {
        process::Item::Exited { code, signal, stderr } => DriverEvent::Exited {
            code,
            error: if stderr.is_empty() { signal.map(|s| format!("agent terminated by signal {s}")) } else { Some(stderr) },
        },
        process::Item::Bad(detail) => DriverEvent::Exited { code: None, error: Some(format!("invalid agent protocol frame ({} diagnostic bytes)", detail.len())) },
        process::Item::Json(_) => unreachable!(),
    }
}

/// Builds the driver of one role from its spec and the crew's launch context.
pub trait DriverFactory: Send {
    fn build(&self, role: Role, spec: &RoleConfig, approvals: Approvals, context: &BuildContext<'_>) -> Result<Box<dyn Driver>>;

    /// The models the agent offers now; `None` when it did not say.
    fn models(&self, _: &Paths, _: AgentKind) -> std::sync::mpsc::Receiver<Vec<crate::live::ModelInfo>> {
        std::sync::mpsc::channel().1
    }
}

/// Test factory that fails when the engine first needs to launch a role.
#[cfg(test)]
pub struct StubFactory;

#[cfg(test)]
impl DriverFactory for StubFactory {
    fn build(&self, _: Role, spec: &RoleConfig, _: Approvals, _: &BuildContext<'_>) -> Result<Box<dyn Driver>> {
        anyhow::bail!("real {} driver not built yet", spec.agent)
    }
}

/// Starts the headless driver for a role from frag's isolated launch configuration.
pub struct RealFactory;

impl DriverFactory for RealFactory {
    fn models(&self, paths: &Paths, agent: AgentKind) -> std::sync::mpsc::Receiver<Vec<crate::live::ModelInfo>> {
        let paths = paths.clone();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Ok(models) = Config::load(&paths).and_then(|cfg| catalog::fetch(&paths, &cfg, agent)) {
                let _ = send.send(models);
            }
        });
        receive
    }

    fn build(&self, role: Role, spec: &RoleConfig, approvals: Approvals, context: &BuildContext<'_>) -> Result<Box<dyn Driver>> {
        let cfg = Config::load(context.paths)?;
        let req = role_request(role, spec, approvals, context, &cfg)?;
        match spec.agent {
            AgentKind::Claude => Ok(Box::new(claude::ClaudeDriver::launch(req, cfg.agent(spec.agent), context.paths)?)),
            AgentKind::Codex => Ok(Box::new(codex::CodexDriver::launch(req, cfg.agent(spec.agent), context.paths)?)),
            AgentKind::Agy => Ok(Box::new(agy::AgyDriver::launch(req, cfg.agent(spec.agent), context.paths)?)),
        }
    }
}

fn role_request(role: Role, spec: &RoleConfig, approvals: Approvals, context: &BuildContext<'_>, cfg: &Config) -> Result<HeadlessRequest> {
    let mut injection = crate::launch::shared_injection(context.paths, cfg, spec.agent, context.cwd)?;
    if role.access() == Access::ToolsOnly {
        injection.mcp.clear();
        // LIVE-CHECK: Codex read-only sandbox and Agy plan mode still expose some
        // vendor tools. Verify a supported way to remove them from the Coordinator.
    }
    let subagents = role_subagents(context.paths, cfg, role, spec);
    injection.subagents = subagents.iter().map(|(name, _, file)| (name.clone(), file.clone())).collect();
    let allowed: Vec<String> = subagents.iter().map(|(name, _, _)| name.clone()).collect();
    // Claude: enforced with deny rules. Codex: no agent tools when none is allowed, otherwise
    // the role instructions say so, as for Agy.
    injection.denied_subagents = denied_subagents(context.paths, &allowed);
    let scope = if role.access() == Access::ToolsOnly {
        String::new()
    } else {
        crate::render::subagent_scope_note(&allowed)
    };
    injection.instructions_text = match spec.agent {
        AgentKind::Claude => None,
        // Codex already loads `$CODEX_HOME/AGENTS.md` (written by env::sync before every launch)
        // on thread/start and retains it across thread/resume; avoid duplicating shared rules in
        // developerInstructions and pass only the role-specific subagent scope note.
        AgentKind::Codex => (!scope.is_empty()).then(|| scope.trim_start().to_owned()),
        AgentKind::Agy => Some(format!("{}{}{scope}", crate::render::agy_instructions(context.paths),
            crate::render::subagents_section(&subagents, "follow it yourself, or give its instructions and the task to a separate process"))),
    };
    Ok(HeadlessRequest {
        cwd: context.cwd.to_owned(), model: spec.model.clone(), effort: spec.effort.clone(),
        crew: context.crew.to_owned(), role, frag_session: context.frag_session.to_owned(),
        driver_id: context.driver_id.to_owned(), resume: context.resume.map(str::to_owned), frag_paths: context.paths.clone(),
        role_prompt: context.instructions.to_owned(), access: role.access(), approvals, injection,
    })
}

/// The shared subagents a role may use: those enabled for its agent and in its own list. The
/// Coordinator only coordinates and gets none (design §11).
pub fn role_subagents(paths: &Paths, cfg: &Config, role: Role, spec: &RoleConfig) -> Vec<(String, String, std::path::PathBuf)> {
    if role.access() == Access::ToolsOnly {
        return Vec::new();
    }
    let mut agents = crate::settings::subagents_for(paths, cfg, spec.agent);
    agents.retain(|(name, _, _)| spec.allows_subagent(name));
    agents
}

/// Claude's built-in subagents. A crew role gets none of them unless it is a shared subagent.
const CLAUDE_BUILTIN_SUBAGENTS: [&str; 5] = ["Explore", "general-purpose", "Plan", "statusline-setup", "claude-code-guide"];

/// Subagents a Claude crew role must not use: every shared one (frag's Claude home holds them
/// all) and every built-in one that is not in `allowed`; `*` when nothing is allowed.
pub fn denied_subagents(paths: &Paths, allowed: &[String]) -> Vec<String> {
    if allowed.is_empty() {
        return vec!["*".into()];
    }
    let shared = crate::settings::subagents(paths).into_iter().map(|(name, _)| name);
    let builtin = CLAUDE_BUILTIN_SUBAGENTS.iter().map(|name| name.to_string());
    let mut denied: Vec<String> = shared.chain(builtin).filter(|name| !allowed.contains(name)).collect();
    denied.sort();
    denied.dedup();
    denied
}

/// Where a crew's drivers come from: a script (tests, hidden CLI path) or real agents.
pub enum DriverSource {
    Mock(mock::Script),
    Real(Box<dyn DriverFactory>),
}

impl From<mock::Script> for DriverSource {
    fn from(script: mock::Script) -> Self { Self::Mock(script) }
}

impl DriverSource {
    /// Persisted identity: the script hash for a mock crew, `None` for real agents.
    pub fn fixture_id(&self) -> Result<Option<String>> {
        Ok(match self {
            Self::Mock(script) => {
                let mut hasher = DefaultHasher::new();
                hasher.write(&serde_json::to_vec(script)?);
                Some(format!("{:016x}", hasher.finish()))
            }
            Self::Real(_) => None,
        })
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Mock(_) => "Mock driver",
            Self::Real(_) => "Driver",
        }
    }
}

#[cfg(test)]
mod test_support {
    use super::*;
    use anyhow::Context;
    use std::time::Instant;

    pub fn fixture(name: &str) -> String {
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/crew").join(name)).unwrap()
    }

    pub fn turn(text: &str) -> TurnInput {
        TurnInput { role: Role::Executor, text: text.into(), images: Vec::new(), output_schema: None, native_id: Some("old-native-id".into()) }
    }

    pub fn next(driver: &mut dyn Driver) -> Result<DriverEvent> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = driver.poll()? { return Ok(event); }
            (Instant::now() < deadline).then_some(()).context("timed out waiting for fixture event")?;
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
#[test]
fn role_startup_instructions() -> Result<()> {
    use crate::{adapters::{agy, claude, codex}, crew::prompts};
    use std::fs;

    let dir = tempfile::tempdir()?;
    let paths = Paths::with_home(dir.path());
    fs::create_dir_all(paths.config_dir.join("agents"))?;
    fs::write(paths.config_dir.join("config.toml"), r#"[frag]
agents = ["claude", "codex", "agy"]"#)?;
    fs::write(paths.config_dir.join("AGENTS.md"), "Shared instructions.")?;
    fs::write(paths.config_dir.join("agents/lint.md"), "---\nname: lint\ndescription: Check style.\n---\n")?;
    let cfg = Config::load(&paths)?;
    for role in Role::ALL {
        for agent in AgentKind::ALL {
            let spec = RoleConfig { agent, model: String::new(), effort: String::new(), subagents: Vec::new() };
            let mut instructions = prompts::load(&paths.config_dir, role)?;
            if role == Role::Executor {
                instructions.push_str("\n\n");
                instructions.push_str(prompts::executor_handoff(agent));
            }
            let context = BuildContext { paths: &paths, cwd: dir.path(), crew: "crew", frag_session: "session",
                driver_id: "driver", instructions: &instructions, resume: None };
            let req = role_request(role, &spec, Approvals::Ask, &context, &cfg)?;
            let text = match agent {
                AgentKind::Claude => claude::headless_system_prompt(&req)?,
                AgentKind::Codex => codex::CodexAdapter::new(paths.codex_root()).headless_command(&req, cfg.agent(agent))?.1.developer_instructions,
                AgentKind::Agy => agy::AgyAdapter::new(paths.agy_root()).headless_command(&req, cfg.agent(agent))?.1.preamble,
            };
            println!("{role} {agent} {} bytes", text.len());
            assert!(text.ends_with(&instructions));
            if agent == AgentKind::Codex {
                let home_agents = fs::read_to_string(paths.codex_root().join("AGENTS.md"))?;
                assert!(home_agents.starts_with("Shared instructions."));
                assert!(home_agents.contains("- lint: Check style."));
                assert!(!text.contains("Shared instructions."));
            } else {
                assert!(text.starts_with("Shared instructions."));
                let catalog = agent != AgentKind::Claude && role != Role::Coordinator;
                assert_eq!(text.contains("- lint: Check style."), catalog);
            }
            let scope_note = agent != AgentKind::Claude && role != Role::Coordinator;
            assert_eq!(text.contains("## Subagent scope"), scope_note);
            assert_eq!(req.injection.subagents.is_empty(), role == Role::Coordinator);
        }
    }
    Ok(())
}

#[test]
fn codex_crew_roles_deliver_shared_rules_once_via_agents_md_including_on_resume() -> Result<()> {
    use crate::{adapters::codex, crew::prompts};
    use std::fs;

    let dir = tempfile::tempdir()?;
    let paths = Paths::with_home(dir.path());
    fs::create_dir_all(paths.config_dir.join("agents"))?;
    fs::write(paths.config_dir.join("config.toml"), "[frag]\nagents = [\"codex\"]\n")?;
    fs::write(paths.config_dir.join("AGENTS.md"), "Shared Codex rules once.")?;
    fs::write(paths.config_dir.join("agents/lint.md"), "---\nname: lint\ndescription: Check style.\n---\n")?;
    let cfg = Config::load(&paths)?;
    for role in Role::ALL {
        let spec = RoleConfig { agent: AgentKind::Codex, model: String::new(), effort: String::new(), subagents: Vec::new() };
        let instructions = prompts::load(&paths.config_dir, role)?;
        for resume in [None, Some("01a27469-0803-7ff1-ac65-1f2aeca3ed3b")] {
            let context = BuildContext { paths: &paths, cwd: dir.path(), crew: "crew", frag_session: "session",
                driver_id: "driver", instructions: &instructions, resume };
            let req = role_request(role, &spec, Approvals::Auto, &context, &cfg)?;
            let home_agents = fs::read_to_string(paths.codex_root().join("AGENTS.md"))?;
            assert!(home_agents.contains("Shared Codex rules once."), "{role}: missing shared rules in CODEX_HOME/AGENTS.md");
            let (_, start) = codex::CodexAdapter::new(paths.codex_root()).headless_command(&req, cfg.agent(AgentKind::Codex))?;
            assert!(!start.developer_instructions.contains("Shared Codex rules once."),
                "{role}: shared rules duplicated in developer_instructions");
            assert!(start.developer_instructions.ends_with(&instructions));
            assert_eq!(start.developer_instructions.contains("## Subagent scope"), role != Role::Coordinator);
        }
    }
    Ok(())
}
