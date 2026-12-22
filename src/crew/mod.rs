//! The crew: roles of different agents that work like subagents of one Coordinator.

pub mod calls;
pub mod def;
pub mod driver;
pub mod flow;
pub mod policy;
pub mod prompts;
pub mod record;
pub mod report;

pub type JobId = i64;

/// Tokens a turn used, for every agent: new input, cached input and output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tokens {
    pub new: u64,
    pub cached: u64,
    pub out: u64,
}
/// A background task's id, as its agent names it.
pub type TaskId = String;
