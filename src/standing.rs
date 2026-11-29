//! What each agent's segments know of a session, so a continuation never resumes a segment that
//! missed prompts or replies made elsewhere: in the other agent, or in a copy that
//! `frag setup --copy sessions` brought up to date after the session went on in frag.

use crate::model::AgentKind;
use crate::store::{DialogMark, SegmentRow, Store};
use anyhow::Result;
use std::collections::HashSet;

/// Where one agent stands in a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Standing {
    pub agent: AgentKind,
    /// Index into the segments: the agent's segment that misses the least (the most recently
    /// active one on ties).
    pub seg: usize,
    /// Prompts of other segments it never got.
    pub prompts: i64,
    /// Turns of other segments whose prompt it got but not every reply.
    pub replies: i64,
}

impl Standing {
    pub fn behind(&self) -> bool {
        self.prompts + self.replies > 0
    }
}

/// Per agent of a session (its segments as `session_segments` gives them), the most recently
/// active agent first.
pub fn standings(store: &Store, segs: &[SegmentRow]) -> Result<Vec<Standing>> {
    let Some(sid) = segs.iter().find_map(|s| s.session_id.clone()) else { return Ok(Vec::new()) };
    let launched = store.last_launches(&sid)?;
    // Opening a segment counts as activity, even when nothing was said there.
    let segs: Vec<SegmentRow> = segs
        .iter()
        .cloned()
        .map(|mut s| {
            if let Some(&at) = launched.get(&(s.agent.as_str().to_string(), s.native_id.clone())) {
                s.last_activity_at = Some(s.last_activity_at.unwrap_or(0).max(at));
            }
            s
        })
        .collect();
    Ok(rank(&segs, &store.dialog_marks(&sid)?))
}

/// `dialog`: every prompt and reply of the session.
fn rank(segs: &[SegmentRow], dialog: &[DialogMark]) -> Vec<Standing> {
    let active = |s: &SegmentRow| s.last_activity_at.or(s.started_at).unwrap_or(0);
    let mut agents: Vec<AgentKind> = Vec::new();
    for s in segs {
        if !agents.contains(&s.agent) {
            agents.push(s.agent);
        }
    }
    // (newest activity of the agent, its last segment index, standing)
    let mut out: Vec<(i64, usize, Standing)> = Vec::new();
    for agent in agents {
        let mut best: Option<((i64, i64, usize), Standing)> = None;
        let (mut newest, mut last) = (i64::MIN, 0);
        for (i, s) in segs.iter().enumerate().filter(|(_, s)| s.agent == agent) {
            let (prompts, replies) = missed(s, dialog);
            // Least missed first; then the most recently active, then the later segment.
            let key = (prompts + replies, -active(s), usize::MAX - i);
            if best.as_ref().is_none_or(|(k, _)| key < *k) {
                best = Some((key, Standing { agent, seg: i, prompts, replies }));
            }
            newest = newest.max(active(s));
            last = i;
        }
        if let Some((_, st)) = best {
            out.push((newest, last, st));
        }
    }
    out.sort_by_key(|x| std::cmp::Reverse((x.0, x.1)));
    out.into_iter().map(|(_, _, st)| st).collect()
}

/// Prompts, and turns with only replies, of other segments that segment `s` never got.
fn missed(s: &SegmentRow, dialog: &[DialogMark]) -> (i64, i64) {
    let mut asked: HashSet<(&str, i64)> = HashSet::new();
    let mut answered: HashSet<(&str, i64)> = HashSet::new();
    for m in dialog.iter().filter(|m| m.segment_id != s.id && !holds(s, m)) {
        if m.prompt {
            asked.insert((m.segment_id.as_str(), m.turn));
        } else {
            answered.insert((m.segment_id.as_str(), m.turn));
        }
    }
    (asked.len() as i64, answered.difference(&asked).count() as i64)
}

/// A segment holds its own items and what a transfer gave it (`covers`); one its agent started
/// holds only its own. A transfer that recorded nothing (from a v1 store) holds what the other
/// segments wrote up to its start.
fn holds(s: &SegmentRow, m: &DialogMark) -> bool {
    match &s.covers {
        Some(c) => c.get(&m.segment_id).is_some_and(|last| m.ord <= *last),
        None if s.origin == "transferred" => matches!((m.ts, s.started_at), (Some(t), Some(at)) if t <= at),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn seg(id: &str, agent: AgentKind, active: i64, covers: Option<&[(&str, i64)]>) -> SegmentRow {
        SegmentRow {
            id: id.into(),
            session_id: Some("s".into()),
            position: None,
            agent,
            native_id: id.into(),
            transcript_path: String::new(),
            cwd: String::new(),
            origin: if covers.is_some() { "transferred".into() } else { "native".into() },
            transferred_from: None,
            import_bytes: 0,
            title: None,
            model: None,
            effort: None,
            git_branch: None,
            started_at: Some(active),
            last_activity_at: Some(active),
            context_tokens: None,
            dialog_chars: 0,
            marker_chars: 0,
            io_chars: 0,
            items_count: 0,
            turns: 0,
            covers: covers.map(|c| c.iter().map(|(k, v)| (k.to_string(), *v)).collect::<HashMap<_, _>>()),
        }
    }

    fn d(seg: &str, ord: i64, turn: i64, prompt: bool) -> DialogMark {
        DialogMark { segment_id: seg.into(), ord, turn, prompt, ts: Some(ord) }
    }

    #[test]
    fn a_copy_brought_up_to_date_after_a_transfer_leaves_the_transfer_behind() {
        // The user's own Claude went on in "orig" after frag transferred it to Codex ("cx", one
        // prompt of its own) and back to Claude ("t", nothing said there yet).
        let segs = vec![
            seg("orig", AgentKind::Claude, 50, None),
            seg("cx", AgentKind::Codex, 20, Some(&[("orig", 1)])),
            seg("t", AgentKind::Claude, 30, Some(&[("orig", 1), ("cx", 1)])),
        ];
        let dialog = vec![
            d("orig", 0, 1, true),
            d("orig", 1, 1, false),
            d("cx", 0, 1, true),
            d("cx", 1, 1, false),
            // Synced later: the reply to the first prompt, then a new prompt and its reply.
            d("orig", 5, 1, false),
            d("orig", 6, 2, true),
            d("orig", 7, 2, false),
        ];
        let st = rank(&segs, &dialog);
        // Claude was active last. "orig" misses Codex's prompt; "t" misses the synced items.
        assert_eq!(st[0], Standing { agent: AgentKind::Claude, seg: 0, prompts: 1, replies: 0 });
        assert_eq!(st[1], Standing { agent: AgentKind::Codex, seg: 1, prompts: 1, replies: 1 });
        assert!(st.iter().all(Standing::behind));
    }

    #[test]
    fn a_late_reply_alone_counts() {
        let segs = vec![seg("orig", AgentKind::Claude, 50, None), seg("t", AgentKind::Codex, 40, Some(&[("orig", 1)]))];
        let st = rank(&segs, &[d("orig", 0, 1, true), d("orig", 1, 1, false), d("orig", 2, 1, false)]);
        assert_eq!(st[1], Standing { agent: AgentKind::Codex, seg: 1, prompts: 0, replies: 1 });
    }

    #[test]
    fn the_segment_that_holds_everything_resumes() {
        let segs = vec![
            seg("orig", AgentKind::Claude, 10, None),
            seg("cx", AgentKind::Codex, 20, Some(&[("orig", 1)])),
            seg("t", AgentKind::Claude, 30, Some(&[("orig", 1), ("cx", 1)])),
        ];
        let st = rank(&segs, &[d("orig", 0, 1, true), d("orig", 1, 1, false), d("cx", 0, 1, true), d("cx", 1, 1, false)]);
        assert_eq!(st[0], Standing { agent: AgentKind::Claude, seg: 2, prompts: 0, replies: 0 });
        assert_eq!(st[1], Standing { agent: AgentKind::Codex, seg: 1, prompts: 0, replies: 0 });
    }

    #[test]
    fn ties_go_to_the_most_recent_segment() {
        // Nothing said anywhere after the transfers: every Claude segment holds everything.
        let segs = vec![
            seg("orig", AgentKind::Claude, 10, None),
            seg("t1", AgentKind::Claude, 30, Some(&[("orig", 1)])),
            seg("t2", AgentKind::Claude, 20, Some(&[("orig", 1)])),
        ];
        let st = rank(&segs, &[d("orig", 0, 1, true), d("orig", 1, 1, false)]);
        assert_eq!(st, vec![Standing { agent: AgentKind::Claude, seg: 1, prompts: 0, replies: 0 }]);
    }

    #[test]
    fn a_transfer_without_a_record_holds_what_came_before_it() {
        // From a v1 store: the transfer started at 40, after orig's first turn (ts = ord here).
        let mut t = seg("t", AgentKind::Codex, 40, None);
        t.origin = "transferred".into();
        let segs = vec![seg("orig", AgentKind::Claude, 50, None), t];
        let st = rank(&segs, &[d("orig", 0, 1, true), d("orig", 1, 1, false), d("orig", 45, 2, true)]);
        assert_eq!(st[1], Standing { agent: AgentKind::Codex, seg: 1, prompts: 1, replies: 0 });
    }
}
