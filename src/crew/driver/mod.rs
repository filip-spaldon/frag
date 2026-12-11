pub mod mock;

use super::model::{Access, Approvals, Role};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
