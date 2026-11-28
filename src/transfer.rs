//! Transfer engine core (SPEC §10): budget, selection plan and rendering into a TransferDoc.
//! Pure functions; summaries, native writes and launching live elsewhere.

use crate::model::{AgentKind, ItemKind, Role, TransferDoc, est_tokens};
use crate::store::ItemRow;
use std::collections::BTreeMap;

/// Token budget for a transfer into a target agent/model.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    /// Effective context window of the target model.
    pub window: u64,
    /// Measured or default overhead of the target (system prompt, tools, instructions).
    pub overhead: u64,
    pub pct: f64,
    pub max_tokens: u64,
}

impl Budget {
    /// `B = min(floor(W × pct) − O, max_tokens)`, never below 4000.
    pub fn tokens(&self) -> i64 {
        let b = (self.window as f64 * self.pct).floor() as i64 - self.overhead as i64;
        b.min(self.max_tokens as i64).max(4000)
    }
}

/// One turn of the dialog: user message(s), agent replies, tool markers.
#[derive(Clone, Debug, Default)]
pub struct TurnBlock {
    pub turn: i64,
    pub agent: Option<AgentKind>,
    pub user: Vec<String>,
    pub assistant: Vec<String>,
    /// Markers with turn prefix, e.g. `[t58 Bash] cargo check` (`!` marks a failed call).
    pub markers: Vec<String>,
    pub compact_summaries: Vec<String>,
    pub tool_calls: usize,
    pub tool_errors: usize,
    /// Paths touched by edit-like tools (for digests).
    pub files: Vec<String>,
}

impl TurnBlock {
    fn user_chars(&self) -> i64 {
        self.user.iter().map(|s| s.chars().count() as i64 + 1).sum()
    }
    fn rest_chars(&self) -> i64 {
        self.assistant.iter().chain(self.markers.iter()).map(|s| s.chars().count() as i64 + 1).sum()
    }
}

/// Groups session items (ordered, session-global turns) into turn blocks. Injected and
/// reasoning items are dropped; compaction summaries are kept aside for reuse.
pub fn build_turns(items: &[ItemRow]) -> Vec<TurnBlock> {
    let mut turns: Vec<TurnBlock> = Vec::new();
    for it in items {
        if turns.last().is_none_or(|t| t.turn != it.turn) {
            turns.push(TurnBlock { turn: it.turn, ..Default::default() });
        }
        let t = turns.last_mut().unwrap();
        match it.kind {
            ItemKind::User => {
                if let Some(x) = it.text.as_deref().filter(|x| !x.trim().is_empty()) {
                    t.user.push(x.trim().to_string());
                }
            }
            ItemKind::Assistant => {
                t.agent = Some(it.agent);
                if let Some(x) = it.text.as_deref().filter(|x| !x.trim().is_empty()) {
                    t.assistant.push(x.trim().to_string());
                }
            }
            ItemKind::Tool => {
                t.agent = Some(it.agent);
                t.tool_calls += 1;
                let failed = it.tool_error == Some(true);
                if failed {
                    t.tool_errors += 1;
                }
                let marker = it.marker.as_deref().unwrap_or("tool");
                let (name, rest) = marker.split_once(' ').unwrap_or((marker, ""));
                let flag = if failed { " !" } else { "" };
                t.markers.push(format!("[t{} {name}{flag}] {rest}", it.turn).trim_end().to_string());
                if is_edit_tool(name) && !rest.is_empty() {
                    for f in rest.split_whitespace().take(5) {
                        t.files.push(f.trim_matches(',').to_string());
                    }
                }
            }
            ItemKind::CompactSummary => {
                if let Some(x) = it.text.as_deref() {
                    t.compact_summaries.push(x.to_string());
                }
            }
            ItemKind::Injected | ItemKind::Reasoning => {}
        }
    }
    turns
}

fn is_edit_tool(name: &str) -> bool {
    matches!(name, "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "apply_patch")
}

/// Selection result (SPEC §10.3).
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// Index into the turn list from which turns are included in full.
    pub full_from: usize,
    /// Turns before `full_from` keep their user messages (false) or are summarized entirely (true).
    pub summarize_users: bool,
    pub budget: i64,
    pub estimated: i64,
}

/// Plans what goes verbatim. `header_tokens` covers header, summary block and digest lines.
pub fn plan(turns: &[TurnBlock], budget: i64, recent: usize, header_tokens: i64, cpt: f64) -> Plan {
    let tok = |c: i64| est_tokens(c, cpt);
    let n = turns.len();
    let users: i64 = turns.iter().map(|t| tok(t.user_chars())).sum();
    let recent_from = n.saturating_sub(recent);
    let recent_rest: i64 = turns[recent_from..].iter().map(|t| tok(t.rest_chars())).sum();
    let mut total = header_tokens + users + recent_rest;
    if total > budget {
        // Fallback (rule 5): header + last 5 turns in full, everything older summarized.
        let from = n.saturating_sub(5.min(recent.max(1)));
        let est = header_tokens
            + turns[from..].iter().map(|t| tok(t.user_chars()) + tok(t.rest_chars())).sum::<i64>();
        return Plan { full_from: from, summarize_users: true, budget, estimated: est };
    }
    let mut full_from = recent_from;
    while full_from > 0 {
        let add = tok(turns[full_from - 1].rest_chars());
        if total + add > budget {
            break;
        }
        total += add;
        full_from -= 1;
    }
    Plan { full_from, summarize_users: false, budget, estimated: total }
}

/// Deterministic digest of the turns that are not carried in full.
pub fn digest(turns: &[TurnBlock]) -> Option<String> {
    let (first, last) = (turns.first()?, turns.last()?);
    let calls: usize = turns.iter().map(|t| t.tool_calls).sum();
    let errors: usize = turns.iter().map(|t| t.tool_errors).sum();
    let mut files: BTreeMap<&str, usize> = BTreeMap::new();
    for f in turns.iter().flat_map(|t| t.files.iter()) {
        *files.entry(f.as_str()).or_default() += 1;
    }
    let mut top: Vec<(&str, usize)> = files.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let names: Vec<&str> = top.iter().take(12).map(|(f, _)| *f).collect();
    let mut s = format!("t{}-t{}: {} tool calls", first.turn, last.turn, calls);
    if errors > 0 {
        s.push_str(&format!(", {errors} failed"));
    }
    if !names.is_empty() {
        s.push_str(&format!("; files changed: {}", names.join(", ")));
    }
    Some(s)
}

/// Latest plain-text compaction summary inside the given turns (free summary, rule 4.1).
pub fn latest_compact_summary(turns: &[TurnBlock]) -> Option<(i64, String)> {
    turns
        .iter()
        .rev()
        .find_map(|t| t.compact_summaries.last().map(|s| (t.turn, s.clone())))
}

/// Dialog text of turns (for an LLM summary prompt).
pub fn dialog_text(turns: &[TurnBlock]) -> String {
    let mut out = String::new();
    for t in turns {
        for u in &t.user {
            out.push_str(&format!("t{} user: {u}\n", t.turn));
        }
        for a in &t.assistant {
            out.push_str(&format!("t{} agent: {a}\n", t.turn));
        }
    }
    out
}

pub struct RenderInput<'a> {
    pub header: &'a str,
    pub summary: Option<&'a str>,
    pub digest: Option<&'a str>,
    pub target: AgentKind,
    pub title: &'a str,
    pub cwd: &'a str,
}

/// Renders the plan into alternating user/assistant messages, starting with the header as a
/// user message and always ending with an assistant message.
pub fn render(turns: &[TurnBlock], plan: &Plan, r: &RenderInput) -> TransferDoc {
    let mut msgs: Vec<(Role, String)> = Vec::new();
    let mut intro = r.header.trim_end().to_string();
    if let Some(s) = r.summary {
        intro.push_str("\n\n## Summary of earlier turns\n");
        intro.push_str(s.trim());
    }
    if let Some(d) = r.digest {
        intro.push_str("\n\n## Digest of earlier turns\n");
        intro.push_str(d);
    }
    let older = &turns[..plan.full_from];
    if !plan.summarize_users && !older.is_empty() {
        intro.push_str("\n\n## Earlier user messages (agent replies summarized above)\n");
        for t in older {
            for u in &t.user {
                intro.push_str(&format!("t{} user: {u}\n", t.turn));
            }
        }
    }
    push(&mut msgs, Role::User, intro);
    push(
        &mut msgs,
        Role::Assistant,
        "Understood. I have the earlier context and will use the frag history tools for details.".into(),
    );
    for t in &turns[plan.full_from..] {
        if !t.user.is_empty() {
            push(&mut msgs, Role::User, t.user.join("\n\n"));
        }
        let mut reply: Vec<String> = t.assistant.clone();
        if !t.markers.is_empty() {
            reply.push(t.markers.join("\n"));
        }
        if !reply.is_empty() {
            push(&mut msgs, Role::Assistant, reply.join("\n\n"));
        }
    }
    if msgs.last().is_some_and(|m| m.0 == Role::User) {
        push(
            &mut msgs,
            Role::Assistant,
            format!("(The previous agent stopped here. Continuing in {}.)", r.target),
        );
    }
    TransferDoc { title: r.title.to_string(), cwd: r.cwd.to_string(), messages: msgs }
}

/// Appends a message, merging it into the previous one when the role repeats.
fn push(msgs: &mut Vec<(Role, String)>, role: Role, text: String) {
    if text.trim().is_empty() {
        return;
    }
    match msgs.last_mut() {
        Some((r, t)) if *r == role => {
            t.push_str("\n\n");
            t.push_str(&text);
        }
        _ => msgs.push((role, text)),
    }
}

/// One-line plan description for the preview, e.g. `#1–#180 summary · #181–#412 verbatim · ≈ 110k of 120k`.
/// The numbers are prompts (turns) of the session.
pub fn describe(turns: &[TurnBlock], plan: &Plan) -> String {
    let k = |v: i64| if v >= 1000 { format!("{}k", v / 1000) } else { v.to_string() };
    // Turn 0 holds what came before the first prompt; it is shown with prompt 1.
    let range = |a: i64, b: i64| {
        let a = a.max(1).min(b);
        if a == b { format!("#{a}") } else { format!("#{a}–#{b}") }
    };
    let mut parts = Vec::new();
    if plan.full_from > 0 {
        let what = if plan.summarize_users { "summary" } else { "summary + your prompts" };
        parts.push(format!("{} {what}", range(turns[0].turn, turns[plan.full_from - 1].turn)));
    }
    if let (Some(a), Some(b)) = (turns.get(plan.full_from), turns.last()) {
        parts.push(format!("{} verbatim", range(a.turn, b.turn)));
    }
    parts.push(format!("≈ {} of {}", k(plan.estimated), k(plan.budget)));
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(turn: i64, kind: ItemKind, text: &str) -> ItemRow {
        ItemRow {
            id: 0,
            segment_id: "claude:a".into(),
            agent: AgentKind::Claude,
            turn,
            kind,
            text: (kind != ItemKind::Tool).then(|| text.to_string()),
            tool_name: None,
            tool_call_id: None,
            marker: (kind == ItemKind::Tool).then(|| text.to_string()),
            tool_input: None,
            tool_output: None,
            tool_error: None,
            chars: text.len() as i64,
            io_chars: 0,
            ts: None,
        }
    }

    fn session(n: i64, reply_len: usize) -> Vec<ItemRow> {
        let mut v = Vec::new();
        for t in 1..=n {
            v.push(row(t, ItemKind::User, &format!("question {t}")));
            v.push(row(t, ItemKind::Injected, "<system-reminder>noise</system-reminder>"));
            v.push(row(t, ItemKind::Assistant, &"a".repeat(reply_len)));
            v.push(row(t, ItemKind::Tool, &format!("Edit src/f{t}.rs")));
        }
        v
    }

    #[test]
    fn everything_fits_gives_full_dialog() {
        let turns = build_turns(&session(20, 100));
        let p = plan(&turns, 100_000, 10, 200, 3.5);
        assert_eq!(p.full_from, 0);
        assert!(!p.summarize_users);
        let doc = render(&turns, &p, &RenderInput { header: "H", summary: None, digest: None, target: AgentKind::Codex, title: "t", cwd: "/w" });
        assert!(doc.messages.iter().all(|(_, t)| !t.contains("system-reminder")));
        assert!(doc.messages.windows(2).all(|w| w[0].0 != w[1].0), "roles alternate");
        assert_eq!(doc.messages.last().unwrap().0, Role::Assistant);
        assert!(doc.messages.iter().any(|(_, t)| t.contains("[t20 Edit] src/f20.rs")));
    }

    #[test]
    fn overflow_keeps_all_user_messages_and_recent_turns() {
        let turns = build_turns(&session(100, 3500));
        // each reply ~1000 tokens; budget fits ~30 replies
        let p = plan(&turns, 31_000, 10, 200, 3.5);
        assert!(p.full_from > 0 && p.full_from <= 90);
        assert!(!p.summarize_users);
        assert!(p.estimated <= 31_000);
        let older = &turns[..p.full_from];
        let d = digest(older).unwrap();
        assert!(d.starts_with("t1-t"));
        let doc = render(&turns, &p, &RenderInput { header: "H", summary: Some("S"), digest: Some(&d), target: AgentKind::Codex, title: "t", cwd: "/w" });
        assert!(doc.messages[0].1.contains("t1 user: question 1"));
        assert!(doc.messages.iter().any(|(_, t)| t.contains("question 100")));
        assert!(describe(&turns, &p).contains("verbatim"));
    }

    #[test]
    fn mandatory_over_budget_falls_back_to_last_five() {
        let turns = build_turns(&session(50, 10_000));
        let p = plan(&turns, 5_000, 10, 200, 3.5);
        assert!(p.summarize_users);
        assert_eq!(p.full_from, 45);
    }

    #[test]
    fn budget_formula() {
        let b = Budget { window: 475_000, overhead: 30_000, pct: 0.6, max_tokens: 200_000 };
        assert_eq!(b.tokens(), 200_000);
        let b = Budget { window: 200_000, overhead: 30_000, pct: 0.6, max_tokens: 200_000 };
        assert_eq!(b.tokens(), 90_000);
    }
}
