pub mod mock;
pub mod process;

use super::config::RoleConfig;
use crate::model::AgentKind;
use super::model::{Access, Approvals, Role};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;

pub type RequestId = String;

// Real protocol adapters read every field in Phase 2b.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct TurnInput {
    pub role: Role,
    pub text: String,
    pub output_schema: Option<Value>,
    pub instructions: String,
    pub native_id: Option<String>,
    pub access: Access,
    pub approvals: Option<Approvals>,
}

#[allow(dead_code)] // Text answers arrive with the real drivers in Phase 2b.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Text(String),
    Permission(bool),
}

#[allow(dead_code)] // A driver that switches at once returns Now (Phase 2b).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    Now,
    NextTurn,
}

// Real protocol adapters implement these methods in Phase 2b.
#[allow(dead_code)]
pub trait Driver: Send {
    fn send(&mut self, turn: TurnInput) -> Result<()>;
    fn steer(&mut self, text: &str) -> Result<bool>;
    fn interrupt(&mut self) -> Result<()>;
    fn answer(&mut self, id: RequestId, answer: Answer) -> Result<()>;
    fn set_model(&mut self, model: &str, effort: Option<&str>) -> Result<Applied>;
    fn native_id(&self) -> Option<&str>;
    fn poll(&mut self) -> Result<Option<DriverEvent>>;
    fn shutdown(self: Box<Self>) -> Result<()>;
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum DriverEvent {
    Ready { native_id: String, model: String },
    TextDelta(String),
    Message(String),
    ToolStart { id: String, parent: Option<String>, name: String, summary: String },
    ToolEnd { id: String, ok: bool, summary: String },
    SubagentStart { id: String, parent: String, name: String, model: Option<String> },
    SubagentEnd { id: String, tokens: u64, summary: String },
    FileChange { path: String, added: u32, removed: u32, patch: Option<String> },
    Question { id: RequestId, text: String, options: Vec<String> },
    Usage { input: u64, output: u64 },
    RateLimited { resets_at: Option<i64> },
    TurnDone { text: String, structured: Option<Value> },
    Exited { code: Option<i32>, error: Option<String> },
    // MockDriver passes structured tool calls through the same inbox as MCP.
    ToolCall { name: String, arguments: Value },
    MockWrite { path: String, text: String },
    Permission { id: RequestId, description: String, path: Option<String> },
}

/// Builds the driver of one role from its spec and the crew's approvals mode. The turn input
/// carries the role's access on `send`.
pub trait DriverFactory: Send {
    fn build(&self, role: Role, spec: &RoleConfig, approvals: Approvals) -> Result<Box<dyn Driver>>;
}

/// Placeholder until the real drivers exist: every build fails with a clear error.
pub struct StubFactory;

impl DriverFactory for StubFactory {
    fn build(&self, _: Role, spec: &RoleConfig, _: Approvals) -> Result<Box<dyn Driver>> {
        anyhow::bail!("real {} driver not built yet", spec.agent)
    }
}

/// The real factory: one match on the role's agent, the only place that picks a driver. Each
/// arm returns the stub error until its protocol adapter exists.
pub struct RealFactory;

impl DriverFactory for RealFactory {
    fn build(&self, role: Role, spec: &RoleConfig, approvals: Approvals) -> Result<Box<dyn Driver>> {
        match spec.agent {
            AgentKind::Claude => StubFactory.build(role, spec, approvals),
            AgentKind::Codex => StubFactory.build(role, spec, approvals),
            AgentKind::Agy => StubFactory.build(role, spec, approvals),
        }
    }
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
