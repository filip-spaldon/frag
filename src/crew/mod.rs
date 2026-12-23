//! The crew: roles of different agents that work like subagents of one Coordinator.

pub mod calls;
pub mod cli;
pub mod commands;
pub mod db;
pub mod def;
pub mod doing;
pub mod driver;
pub mod flow;
pub mod images;
pub mod mentions;
pub mod notify;
pub mod policy;
pub mod prompts;
pub mod record;
pub mod report;
pub mod runner;
pub mod snapshot;
pub mod transcript;
pub mod view;

use serde::{Deserialize, Serialize};

pub type JobId = i64;

/// Tokens a turn used, for every agent: new input, cached input and output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub new: u64,
    pub cached: u64,
    pub out: u64,
}

impl std::ops::AddAssign for Tokens {
    fn add_assign(&mut self, more: Self) {
        self.new += more.new;
        self.cached += more.cached;
        self.out += more.out;
    }
}

/// A background task's id, as its agent names it.
pub type TaskId = String;
