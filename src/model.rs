//! Core types shared by adapters, the store and the UI.

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Claude,
    Codex,
    Agy,
    Copilot,
}

impl AgentKind {
    pub const ALL: [AgentKind; 4] = [AgentKind::Claude, AgentKind::Codex, AgentKind::Agy, AgentKind::Copilot];

    pub fn as_str(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
            AgentKind::Agy => "agy",
            AgentKind::Copilot => "copilot",
        }
    }

    /// Name shown in the TUI.
    pub fn name(self) -> &'static str {
        match self {
            AgentKind::Claude => "Claude",
            AgentKind::Codex => "Codex",
            AgentKind::Agy => "Agy",
            AgentKind::Copilot => "Copilot",
        }
    }

    /// The product, for somebody who has none of them yet.
    pub fn product(self) -> &'static str {
        match self {
            AgentKind::Claude => "Claude Code",
            AgentKind::Codex => "Codex",
            AgentKind::Agy => "Antigravity (agy)",
            AgentKind::Copilot => "GitHub Copilot",
        }
    }

    /// The command that signs the user in to it.
    pub fn sign_in(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude auth login",
            AgentKind::Codex => "codex login",
            AgentKind::Agy => "agy login",
            AgentKind::Copilot => "copilot login",
        }
    }

    /// Whether its subagents can be switched off.
    pub fn can_be_alone(self) -> bool { matches!(self, AgentKind::Claude | AgentKind::Copilot) }

    /// One-letter tag used in compact agent chains, e.g. `C→X`, and in the session list.
    pub fn short(self) -> char {
        match self {
            AgentKind::Claude => 'C',
            AgentKind::Codex => 'X',
            AgentKind::Agy => 'A',
            AgentKind::Copilot => 'G',
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "claude" => Some(AgentKind::Claude),
            "codex" => Some(AgentKind::Codex),
            "agy" => Some(AgentKind::Agy),
            "copilot" => Some(AgentKind::Copilot),
            _ => None,
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&agent| agent == self).unwrap()
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ItemKind {
    /// A real user message (starts a turn).
    User,
    /// Agent text reply.
    Assistant,
    /// A tool call (input, output, marker).
    Tool,
    /// A plain-text compaction summary written by the agent (Claude `isCompactSummary`).
    CompactSummary,
    /// Context injected by the harness: system reminders, hook output, skill bodies,
    /// environment context, kept outside the main dialog.
    Injected,
    /// Plain reasoning text when available.
    Reasoning,
}

impl ItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ItemKind::User => "user",
            ItemKind::Assistant => "assistant",
            ItemKind::Tool => "tool",
            ItemKind::CompactSummary => "compact_summary",
            ItemKind::Injected => "injected",
            ItemKind::Reasoning => "reasoning",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "user" => ItemKind::User,
            "assistant" => ItemKind::Assistant,
            "tool" => ItemKind::Tool,
            "compact_summary" => ItemKind::CompactSummary,
            "injected" => ItemKind::Injected,
            "reasoning" => ItemKind::Reasoning,
            _ => return None,
        })
    }
}

/// A tool call as parsed from a native transcript.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolCall {
    pub call_id: String,
    /// Native tool name (`Bash`, `Edit`, `exec`, `apply_patch`, `mcp__x__y`, ...).
    pub name: String,
    /// Raw input: JSON for structured tools, plain text for custom tools.
    pub input: String,
    /// One-line summary without the turn prefix, e.g. `Bash cargo check --workspace`.
    pub marker: String,
    pub output: Option<String>,
    pub is_error: Option<bool>,
}

/// One transcript item produced by an adapter parser.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedItem {
    /// Stable id for idempotent ingest (Claude record uuid + block index, Codex ordinal/line).
    pub source_ref: String,
    pub kind: ItemKind,
    pub text: Option<String>,
    pub tool: Option<ToolCall>,
    /// Unix time in milliseconds.
    pub ts: Option<i64>,
    /// True for a real user message (not tool results, not injected context).
    pub starts_turn: bool,
}

/// A tool output that arrived separately from its call (possibly in a later parse batch).
#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutput {
    pub call_id: String,
    pub output: String,
    pub is_error: bool,
}

/// Segment metadata discovered while parsing. `None` means unknown or unchanged.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SegmentMeta {
    pub native_id: Option<String>,
    pub cwd: Option<String>,
    /// The folder the session started in; a later `cd` does not change it.
    pub start_cwd: Option<String>,
    pub title: Option<String>,
    /// The transcript recorded a user rename, as opposed to an automatic title.
    pub custom_title: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub git_branch: Option<String>,
    pub started_at: Option<i64>,
    pub last_activity_at: Option<i64>,
    /// Last known context size in tokens, from usage records.
    pub context_tokens: Option<i64>,
    /// How the native session was started: Claude `entrypoint` (`cli`, `sdk-cli`, `sdk-ts`, ...),
    /// Codex `source` (`cli`, `exec`, `vscode`, ...), `print` for `agy -p`.
    pub source: Option<String>,
    /// Subagent / sidechain transcript: not a top-level session, skipped by ingest.
    pub is_subagent: bool,
    /// A side question thread (Codex `/side`, Agy `/btw`): the native id of the conversation it
    /// was asked in. Ingest stores its `ParseOutput::side` under that parent and creates no
    /// session for it.
    pub side_of: Option<String>,
}

/// A side question asked inside a session (`/btw`, `/side`), outside its main dialog. The agent
/// keeps it out of the conversation's context.
#[derive(Clone, Debug, PartialEq)]
pub struct SideQa {
    /// Stable within the agent: `<side native id>#<n>` (Claude: `<session id>@<asked at>`).
    pub key: String,
    /// Unix time in milliseconds.
    pub asked_at: Option<i64>,
    pub question: String,
    /// `None` while unanswered, or when the agent keeps no answer (Claude `/btw`).
    pub answer: Option<String>,
}

/// Question/answer pairs of a side thread: each real user message opens one, and the agent
/// replies that follow it (until the next question) are its answer. `side_id` keys them.
pub fn side_pairs(side_id: &str, items: &[ParsedItem]) -> Vec<SideQa> {
    let mut out: Vec<SideQa> = Vec::new();
    for it in items {
        let text = it.text.as_deref().unwrap_or("").trim();
        match it.kind {
            ItemKind::User if !text.is_empty() => out.push(SideQa {
                key: format!("{side_id}#{}", out.len() + 1),
                asked_at: it.ts,
                question: text.to_string(),
                answer: None,
            }),
            ItemKind::Assistant if !text.is_empty() => {
                if let Some(qa) = out.last_mut() {
                    qa.answer = Some(match qa.answer.take() {
                        Some(a) => format!("{a}\n\n{text}"),
                        None => text.to_string(),
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// Result of parsing a transcript from a byte offset.
#[derive(Clone, Debug, Default)]
pub struct ParseOutput {
    pub meta: SegmentMeta,
    /// The native store is still writing metadata needed to classify this snapshot.
    pub retry: bool,
    /// Codex marked the history as paginated but the rollout has no readable items.
    pub paginated_unreadable: bool,
    /// Native sessions this one goes on in: Claude Code starts a new file when a session moves to the background.
    pub continued_in: Vec<String>,
    /// Native sessions this one took its history from: a fork, or the file it went on from.
    pub derived_from: Vec<String>,
    /// A link in Codex's developer message at session start.
    pub developer_link: Option<String>,
    pub items: Vec<ParsedItem>,
    pub outputs: Vec<ToolOutput>,
    /// Something in it is damaged, so what is missing here may still be there.
    pub broken: bool,
    /// Byte offset just after the last complete line that was consumed.
    pub new_offset: u64,
    /// Number of ignored records with an unknown type (reported by `frag doctor`).
    pub unknown_records: u64,
    /// Side questions of a side thread (`meta.side_of`), in the order they were asked.
    pub side: Vec<SideQa>,
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Local date and time, `2026-11-28 11:51`.
pub fn local_time(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map_or_else(|| "-".into(), |t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
}

/// Parses an RFC 3339 timestamp (e.g. `2026-11-27T21:21:37.961Z`) to unix milliseconds.
pub fn parse_ts(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis())
}

/// Rough token estimate for a text length, using an agent-specific chars-per-token ratio.
pub fn est_tokens(chars: i64, chars_per_token: f64) -> i64 {
    if chars <= 0 {
        return 0;
    }
    (chars as f64 / chars_per_token).ceil() as i64
}
