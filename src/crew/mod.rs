//! The crew: roles of different agents that work like subagents of one Coordinator.

pub mod aside;
pub mod calls;
pub mod cli;
pub mod commands;
pub mod db;
pub mod def;
pub mod doing;
pub mod driver;
pub mod flow;
pub mod images;
pub mod explain;
pub mod later;
pub mod mentions;
pub mod notify;
pub mod policy;
pub mod progress;
pub mod prompts;
pub mod queue;
pub mod record;
pub mod report;
pub mod runner;
pub mod snapshot;
pub mod subagents;
pub mod title;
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

/// What fills the context of a role's own session, as its agent said it last.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextUse {
    /// None: the agent has not said it, or not since it made room.
    pub used: Option<u64>,
    /// All that fits.
    pub size: Option<u64>,
    /// When the agent made room last.
    pub room_at: Option<i64>,
}

/// `<1k`, `164k`, `1M`, `1.4M`.
pub fn amount(tokens: u64) -> String {
    match tokens {
        0..1_000 => "<1k".into(),
        1_000..999_500 => format!("{}k", (tokens + 500) / 1_000),
        _ => {
            let tenths = (tokens + 50_000) / 100_000;
            if tenths.is_multiple_of(10) { format!("{}M", tenths / 10) } else { format!("{}.{}M", tenths / 10, tenths % 10) }
        }
    }
}

/// A background task's id, as its agent names it.
pub type TaskId = String;
