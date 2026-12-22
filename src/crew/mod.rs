//! The crew: roles of different agents that work like subagents of one Coordinator.

pub mod def;
pub mod flow;
pub mod policy;
pub mod record;

pub type JobId = i64;
/// A background task's id, as its agent names it.
pub type TaskId = String;
