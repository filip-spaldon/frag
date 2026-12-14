use serde::{Deserialize, Serialize};
use std::fmt;
use std::num::NonZeroU64;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ContextUsage {
    pub input: u64,
    pub window: NonZeroU64,
}

impl ContextUsage {
    pub fn from_counts(input: Option<u64>, window: Option<u64>) -> Option<Self> {
        Some(Self { input: input?, window: NonZeroU64::new(window?)? })
    }

    pub fn percent(self) -> u128 {
        let window = u128::from(self.window.get());
        (u128::from(self.input) * 100 + window / 2) / window
    }
}

macro_rules! names {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
        pub enum $name {
            $(#[serde(rename = $text)] $variant),+
        }

        impl fmt::Display for $name {
            fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str(match self { $(Self::$variant => $text),+ })
            }
        }

        impl FromStr for $name {
            type Err = anyhow::Error;
            fn from_str(text: &str) -> anyhow::Result<Self> {
                match text {
                    $($text => Ok(Self::$variant),)+
                    _ => anyhow::bail!("invalid {}: {text}", stringify!($name)),
                }
            }
        }
    };
}

names!(Role {
    Coordinator => "coordinator", Planner => "planner", Executor => "executor",
    Tester => "tester", Reviewer => "reviewer",
});
names!(Access { ToolsOnly => "tools-only", ReadOnly => "read-only", Write => "write", Tests => "tests" });
names!(Changes { Snapshots => "snapshots", Git => "git", Off => "off" });
names!(Approvals { Auto => "auto", Ask => "ask", Bypass => "bypass" });
names!(Questions { Ask => "ask", Assume => "assume" });
names!(Routing { Auto => "auto", Fixed => "fixed" });
names!(Level { Simple => "simple", Normal => "normal", Hard => "hard" });
names!(Check { Auto => "auto", Always => "always", Off => "off" });
names!(Status {
    Idle => "idle", Running => "running", Paused => "paused", Waiting => "waiting",
    Done => "done", Stopped => "stopped",
});
names!(TaskStatus {
    Pending => "pending", Running => "running", Testing => "testing", Reviewing => "reviewing",
    Accepted => "accepted", Blocked => "blocked", Skipped => "skipped", Proposed => "proposed",
});

#[allow(clippy::derivable_impls)] // `names!` writes the variants.
impl Default for Routing {
    fn default() -> Self { Self::Auto }
}

impl Level {
    pub fn next(self) -> Option<Self> {
        match self {
            Self::Simple => Some(Self::Normal),
            Self::Normal => Some(Self::Hard),
            Self::Hard => None,
        }
    }
}

impl Role {
    pub const ALL: [Self; 5] = [Self::Coordinator, Self::Planner, Self::Executor, Self::Tester, Self::Reviewer];

    pub fn required(self) -> bool {
        matches!(self, Self::Coordinator | Self::Executor)
    }

    pub fn access(self) -> Access {
        match self {
            Self::Coordinator => Access::ToolsOnly,
            Self::Planner | Self::Reviewer => Access::ReadOnly,
            Self::Executor => Access::Write,
            Self::Tester => Access::Tests,
        }
    }
}

pub type TaskId = i64;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TaskInput {
    pub title: String,
    #[serde(default)]
    pub details_md: String,
    pub verify_md: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Task {
    pub id: TaskId,
    pub ord: i64,
    #[serde(flatten)]
    pub input: TaskInput,
    pub status: TaskStatus,
    pub tries: u32,
    pub before_ref: Option<String>,
    pub after_ref: Option<String>,
    pub diff_stat: Option<String>,
    pub test: Option<serde_json::Value>,
    pub review: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Event {
    pub id: i64,
    pub ts: i64,
    pub kind: String,
    pub role: Option<Role>,
    pub task_id: Option<TaskId>,
    pub parent_id: Option<i64>,
    pub text: String,
    pub payload: serde_json::Value,
}

#[derive(Clone, Debug)]
pub struct InboxItem {
    pub id: i64,
    pub kind: String,
    pub payload: serde_json::Value,
}
