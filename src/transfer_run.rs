//! Transfer orchestration (SPEC §10): preview, summary, native write or seeded pages, launch.

use crate::adapters::{self, Adapter};
use crate::cli::Ctx;
use crate::launch::{self, LaunchOutcome, LaunchSpec};
use crate::model::{AgentKind, Role, SegmentMeta, TransferDoc, est_tokens};
use crate::store::{IngestState, SegmentRow, SegmentUpsert};
use crate::summary;
use crate::transfer::{self, Budget, Plan, RenderInput, TurnBlock};
use anyhow::{Context, Result, bail};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

/// Tokens per page of a seeded transfer.
const PAGE_TOKENS: usize = 20_000;
/// Token reserve for an LLM summary when planning (replaced by the real size when known).
const SUMMARY_RESERVE: i64 = 1800;

#[derive(Clone, Debug)]
pub struct Preview {
    pub session_id: String,
    pub target: AgentKind,
    pub model: String,
    pub mode: String,
    pub turns: usize,
    pub dialog_tokens: i64,
    pub marker_tokens: i64,
    pub io_tokens: i64,
    pub window: u64,
    pub budget: i64,
    pub plan: String,
    pub summary: String,
}

impl Preview {
    pub fn text(&self) -> String {
        let k = |v: i64| if v >= 1000 { format!("{}k", v / 1000) } else { v.to_string() };
        format!(
            "session {} -> {} ({}), mode {}\nsize: {} turns | dialog ~{} | markers ~{} | tool I/O ~{} tokens\nwindow {} | budget {}\nplan: {}\nsummary: {}",
            &self.session_id.chars().take(8).collect::<String>(),
            self.target,
            self.model,
            self.mode,
            self.turns,
            k(self.dialog_tokens),
            k(self.marker_tokens),
            k(self.io_tokens),
            k(self.window as i64),
            k(self.budget),
            self.plan,
            self.summary
        )
    }
}

struct Prepared {
    segs: Vec<SegmentRow>,
    title: String,
    cwd: String,
    turns: Vec<TurnBlock>,
    plan: Plan,
    mode: String,
    window: u64,
    cpt: f64,
    model: String,
    /// Compact summary covering the older turns, when present.
    compact: Option<String>,
}

fn resolve_mode(ctx: &Ctx, mode: Option<&str>) -> Result<String> {
    let m = mode.unwrap_or(&ctx.cfg.transfer.mode);
    match m {
        "auto" | "native" => Ok("native".into()),
        "seeded" => Ok("seeded".into()),
        other => bail!("unknown transfer mode '{other}' (auto|native|seeded)"),
    }
}

fn refresh_session(ctx: &Ctx, segs: &[SegmentRow]) -> Result<()> {
    let noise_res = crate::noise::compile(&ctx.cfg.noise.extra_patterns);
    for s in segs {
        let ad = adapters::adapter(s.agent, &ctx.paths);
        let p = PathBuf::from(&s.transcript_path);
        if p.exists() {
            crate::ingest::ingest_file_with(&ctx.store, ad.as_ref(), &p, &noise_res)?;
        }
    }
    Ok(())
}

fn header(p: &Prepared, sid: &str, target: AgentKind, plan: &Plan, summary_note: &str) -> String {
    let agents: Vec<String> = p
        .segs
        .iter()
        .enumerate()
        .map(|(i, s)| format!("{}. {} {} ({} turns)", i + 1, s.agent, s.model.as_deref().unwrap_or("?"), s.turns))
        .collect();
    let mut prev: Vec<String> = Vec::new();
    for s in &p.segs {
        let a = s.agent.to_string();
        if !prev.contains(&a) {
            prev.push(a);
        }
    }
    let branch = p.segs.iter().rev().find_map(|s| s.git_branch.clone());
    let mut h = format!("# frag session handoff\nYou are continuing frag session {sid} (\"{}\"), previously handled by {}. You are now {target}.\nWorking directory: {}{}\nSegments: {}\n",
        p.title,
        prev.join(" and "),
        p.cwd,
        branch.map(|b| format!(" (git branch {b})")).unwrap_or_default(),
        agents.join("; "));
    let t = &p.turns;
    if plan.full_from > 0 {
        h.push_str(&format!(
            "Turns t{}-t{} are summarized{} below; turns t{}-t{} follow verbatim (agent text and tool markers).\n",
            t[0].turn,
            t[plan.full_from - 1].turn,
            if plan.summarize_users { "" } else { " (all user messages are kept)" },
            t.get(plan.full_from).map(|x| x.turn).unwrap_or(0),
            t.last().map(|x| x.turn).unwrap_or(0)
        ));
        if !summary_note.is_empty() {
            h.push_str(summary_note);
        }
    } else if let (Some(a), Some(b)) = (t.first(), t.last()) {
        h.push_str(&format!("Turns t{}-t{} follow verbatim (agent text and tool markers).\n", a.turn, b.turn));
    }
    h.push_str("To look up anything omitted or abridged, use the frag MCP tools (server `frag`): `history_search` (query), `history_show` (turns like \"58\" or \"120-140\"), `history_tool_output` (ref like \"t58#2\"), `history_sessions`. Turn numbers match markers such as [t58 Bash]. Continue the work from where the previous agent stopped.");
    h
}

fn prepare(ctx: &Ctx, sid: &str, target: AgentKind, model: Option<&str>, mode: Option<&str>, cap: Option<u64>) -> Result<Prepared> {
    let segs = ctx.store.session_segments(sid)?;
    if segs.is_empty() {
        bail!("session has no segments");
    }
    refresh_session(ctx, &segs)?;
    let segs = ctx.store.session_segments(sid)?;
    let sess = ctx.store.session(sid)?;
    let items = ctx.store.session_items(sid, false)?;
    let turns = transfer::build_turns(&items);
    if turns.is_empty() {
        bail!("session has no dialog to transfer");
    }
    let acfg = ctx.cfg.agent(target);
    let model = model.map(str::to_string).unwrap_or_else(|| acfg.default_model.clone());
    let ad = adapters::adapter(target, &ctx.paths);
    let window = ad.context_window(&model, acfg);
    let cpt = acfg.chars_per_token;
    let t = &ctx.cfg.transfer;
    let budget = Budget { window, overhead: t.overhead_tokens, pct: t.budget_pct, max_tokens: cap.unwrap_or(t.max_tokens) }.tokens();
    let cwd = segs.last().map(|s| s.cwd.clone()).unwrap_or(sess.cwd.clone());
    let mut p = Prepared {
        segs,
        title: sess.title,
        cwd,
        turns: Vec::new(),
        plan: Plan { full_from: 0, summarize_users: false, budget, estimated: 0 },
        mode: resolve_mode(ctx, mode)?,
        window,
        cpt,
        model,
        compact: None,
    };
    p.turns = turns;
    // First pass with a reserve for the summary; second pass with the real compact summary size.
    let mut reserve = SUMMARY_RESERVE;
    for _ in 0..2 {
        let h = header(&p, sid, target, &p.plan.clone(), "");
        let htok = est_tokens(h.chars().count() as i64, cpt) + reserve + 200;
        p.plan = transfer::plan(&p.turns, budget, t.recent_turns, htok, cpt);
        p.compact = if p.plan.full_from > 0 {
            transfer::latest_compact_summary(&p.turns[..p.plan.full_from]).map(|x| x.1)
        } else {
            None
        };
        match &p.compact {
            Some(c) => reserve = est_tokens(c.chars().count() as i64, cpt),
            None => break,
        }
    }
    Ok(p)
}

/// `cap` overrides `transfer.max_tokens` for this transfer only.
pub fn preview(ctx: &Ctx, sid: &str, target: AgentKind, model: Option<&str>, mode: Option<&str>, cap: Option<u64>) -> Result<Preview> {
    let p = prepare(ctx, sid, target, model, mode, cap)?;
    let tok = |c: i64| est_tokens(c, p.cpt);
    let summary = if p.plan.full_from == 0 {
        "none (everything verbatim)".to_string()
    } else if p.compact.is_some() {
        "Claude compact summary + digest".to_string()
    } else {
        let upto = p.turns[p.plan.full_from - 1].turn;
        match ctx.store.cached_summary(sid, upto, "llm")? {
            Some((_, m)) => format!("cached LLM summary ({}) + digest", m.unwrap_or_default()),
            None => format!("LLM summary via `{}` (falls back to digest) + digest", ctx.cfg.transfer.summary_command.join(" ")),
        }
    };
    Ok(Preview {
        session_id: sid.to_string(),
        target,
        model: p.model.clone(),
        mode: p.mode.clone(),
        // Prompts; turn 0 holds what came before the first prompt.
        turns: p.turns.iter().filter(|t| t.turn > 0).count(),
        dialog_tokens: tok(p.segs.iter().map(|s| s.dialog_chars).sum()),
        marker_tokens: tok(p.segs.iter().map(|s| s.marker_chars).sum()),
        io_tokens: tok(p.segs.iter().map(|s| s.io_chars).sum()),
        window: p.window,
        budget: p.plan.budget,
        plan: transfer::describe(&p.turns, &p.plan),
        summary,
    })
}

/// Chooses the summary of the older turns: compact summary, cached or fresh LLM summary, or none.
fn pick_summary(ctx: &Ctx, sid: &str, p: &Prepared) -> Result<(Option<String>, String)> {
    if p.plan.full_from == 0 {
        return Ok((None, String::new()));
    }
    if let Some(c) = &p.compact {
        return Ok((Some(c.clone()), "The summary below is the previous agent's own compaction summary.\n".into()));
    }
    let older = &p.turns[..p.plan.full_from];
    let upto = older.last().unwrap().turn;
    if let Some((text, _)) = ctx.store.cached_summary(sid, upto, "llm")? {
        return Ok((Some(text), "The summary below was written by an LLM from the dialog; verify details with history_show.\n".into()));
    }
    let dialog = transfer::dialog_text(older);
    if dialog.trim().is_empty() {
        return Ok((None, String::new()));
    }
    eprintln!("frag: summarizing t{}-t{} ...", older[0].turn, upto);
    if let Some(s) = summary::summarize(&dialog, &ctx.paths, &ctx.cfg)? {
        ctx.store.put_summary(sid, upto, "llm", Some(&s.model), &s.text)?;
        return Ok((Some(s.text), "The summary below was written by an LLM from the dialog; verify details with history_show.\n".into()));
    }
    Ok((None, "No model summary is available; only a digest is given.\n".into()))
}

fn build_doc(ctx: &Ctx, sid: &str, target: AgentKind, p: &Prepared) -> Result<TransferDoc> {
    let (summary, note) = pick_summary(ctx, sid, p)?;
    let head = header(p, sid, target, &p.plan, &note);
    let dig = (p.plan.full_from > 0).then(|| transfer::digest(&p.turns[..p.plan.full_from])).flatten();
    Ok(transfer::render(
        &p.turns,
        &p.plan,
        &RenderInput { header: &head, summary: summary.as_deref(), digest: dig.as_deref(), target, title: &p.title, cwd: &p.cwd },
    ))
}

/// Splits a document into pages of at most `PAGE_TOKENS` tokens, keeping messages whole when possible.
pub fn paginate(doc: &TransferDoc, cpt: f64) -> Vec<String> {
    let max = (PAGE_TOKENS as f64 * cpt) as usize;
    let mut pages: Vec<String> = Vec::new();
    let mut cur = String::new();
    for (role, text) in &doc.messages {
        let label = if *role == Role::User { "user" } else { "agent" };
        let mut pieces: Vec<String> = Vec::new();
        let full = format!("{label}:\n{text}\n\n");
        if full.chars().count() <= max {
            pieces.push(full);
        } else {
            // Oversized message: split by lines, then by characters.
            let mut buf = format!("{label}:\n");
            for line in text.lines() {
                let line_chars: Vec<char> = line.chars().collect();
                for chunk in line_chars.chunks(max / 2) {
                    let c: String = chunk.iter().collect();
                    if buf.chars().count() + c.chars().count() + 1 > max {
                        pieces.push(std::mem::take(&mut buf));
                        buf = format!("{label} (continued):\n");
                    }
                    buf.push_str(&c);
                    buf.push('\n');
                }
            }
            buf.push('\n');
            pieces.push(buf);
        }
        for piece in pieces {
            if !cur.is_empty() && cur.chars().count() + piece.chars().count() > max {
                pages.push(std::mem::take(&mut cur));
            }
            cur.push_str(&piece);
        }
    }
    if !cur.is_empty() {
        pages.push(cur);
    }
    pages
}

pub fn transfer_and_launch(
    ctx: &Ctx,
    sid: &str,
    target: AgentKind,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    print: Option<String>,
    cap: Option<u64>,
) -> Result<LaunchOutcome> {
    let p = prepare(ctx, sid, target, model.as_deref(), mode.as_deref(), cap)?;
    let doc = build_doc(ctx, sid, target, &p)?;
    let acfg = ctx.cfg.agent(target);
    let model = Some(p.model.clone());
    let effort = Some(effort.unwrap_or_else(|| acfg.default_effort.clone()));
    let cwd = PathBuf::from(&p.cwd);
    let last = p.segs.last().unwrap();
    if p.mode == "native" {
        let ad = adapters::adapter(target, &ctx.paths);
        let w = ad.write_native(&doc)?;
        register_native(ctx, ad.as_ref(), sid, target, &p, &w, &last.id)?;
        eprintln!("frag: wrote native {target} session {} ({} bytes)", w.native_id, w.bytes);
        let spec = LaunchSpec {
            session_id: sid.to_string(),
            agent: target,
            cwd,
            model,
            effort,
            resume_native: Some(w.native_id.clone()),
            print: print.is_some(),
            prompt: print,
        };
        return launch::launch(ctx, &spec);
    }
    // Seeded: pages for `history_transfer`, then a fresh target session.
    let pages = paginate(&doc, p.cpt);
    std::fs::create_dir_all(&ctx.paths.transfers)?;
    let file = ctx.paths.transfers.join(format!("{sid}.pages.json"));
    std::fs::write(&file, serde_json::to_string(&pages)?)?;
    eprintln!("frag: seeded transfer: {} page(s) in {}", pages.len(), file.display());
    let tool = match target {
        AgentKind::Claude => "mcp__frag__history_transfer",
        AgentKind::Codex => "history_transfer (MCP server `frag`)",
    };
    let mut prompt = format!(
        "This is a continuation of frag session {sid}, started in another agent. Before anything else, call the MCP tool {tool} with page=0, then with each next page (1, 2, ...) until the result says done. Read all pages; they hold the conversation so far. Then continue the work from there."
    );
    if let Some(q) = &print {
        prompt.push_str(&format!(" After loading, answer this question: {q}"));
    }
    let spec = LaunchSpec {
        session_id: sid.to_string(),
        agent: target,
        cwd,
        model,
        effort,
        resume_native: None,
        print: print.is_some(),
        prompt: Some(prompt),
    };
    launch::launch(ctx, &spec)
}

fn register_native(
    ctx: &Ctx,
    ad: &dyn Adapter,
    sid: &str,
    target: AgentKind,
    p: &Prepared,
    w: &adapters::NativeWrite,
    from: &str,
) -> Result<()> {
    let path_s = w.path.to_string_lossy().into_owned();
    let meta = SegmentMeta {
        native_id: Some(w.native_id.clone()),
        cwd: Some(p.cwd.clone()),
        title: Some(p.title.clone()),
        model: Some(p.model.clone()),
        // The written history is skipped by ingest, so the transfer itself is the start.
        started_at: Some(crate::model::now_ms()),
        last_activity_at: Some(crate::model::now_ms()),
        ..Default::default()
    };
    let seg_id = ctx.store.upsert_segment(&SegmentUpsert {
        agent: target,
        native_id: &w.native_id,
        transcript_path: &path_s,
        cwd: &p.cwd,
        meta: &meta,
    })?;
    ctx.store.mark_transferred(&seg_id, Some(from), w.bytes as i64)?;
    let md = std::fs::metadata(&w.path).with_context(|| format!("stat {path_s}"))?;
    ctx.store.put_ingest_state(&IngestState {
        path: path_s,
        agent: ad.kind(),
        inode: md.ino() as i64,
        size: md.len() as i64,
        offset: w.bytes as i64,
        mtime: md.mtime() * 1000 + md.mtime_nsec() / 1_000_000,
    })?;
    ctx.store.attach_segment(&seg_id, sid)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_respect_limit_and_keep_all_text() {
        let doc = TransferDoc {
            title: "t".into(),
            cwd: "/w".into(),
            messages: vec![
                (Role::User, "u".repeat(3000)),
                (Role::Assistant, "a ".repeat(1000)),
                (Role::User, "line\n".repeat(60_000)),
                (Role::Assistant, "done".into()),
            ],
        };
        let pages = paginate(&doc, 3.5);
        let max = (PAGE_TOKENS as f64 * 3.5) as usize;
        assert!(pages.len() >= 3);
        assert!(pages.iter().all(|p| p.chars().count() <= max + 10));
        let all = pages.concat();
        assert!(all.contains("user:\n") && all.contains("agent:\ndone"));
        assert_eq!(all.matches("line").count(), 60_000);
    }
}
