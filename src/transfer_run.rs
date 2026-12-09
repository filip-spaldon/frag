//! Transfer orchestration (SPEC §10): preview, preparation step by step (index, plan, summary,
//! handoff), then the native write or seeded pages and the launch.

use crate::adapters::{self, Adapter};
use crate::cli::Ctx;
use crate::launch::{self, LaunchOutcome, LaunchSpec};
use crate::model::{AgentKind, Role, SegmentMeta, TransferDoc, est_tokens};
use crate::store::{IngestState, SegmentRow, SegmentUpsert};
use crate::summary::{self, Cancelled, Live};
use crate::transfer::{self, Budget, Plan, RenderInput, TurnBlock};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

/// Tokens per page of a seeded transfer.
const PAGE_TOKENS: usize = 20_000;
/// Token reserve for an LLM summary when planning (replaced by the real size when known).
const SUMMARY_RESERVE: i64 = 1800;
/// Expected size of an LLM summary in tokens (the prompt allows 1200 words): a streaming summary
/// shows its progress against it.
const SUMMARY_TOKENS: usize = 1800;
const LLM_NOTE: &str = "The summary below was written by an LLM from the dialog; verify details with history_show.\n";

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
            self.session_id.chars().take(8).collect::<String>(),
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

#[derive(Clone, Debug)]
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
    /// The last item of each segment the handoff holds; the new segment records it.
    covers: HashMap<String, i64>,
}

/// Key of a cached summary: a fingerprint (FNV-1a) of the dialog it summarizes.
fn summary_key(older: &[TurnBlock]) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in transfer::dialog_text(older).bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    h as i64
}

/// One step of preparing a transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Index,
    Plan,
    Summary,
    Build,
}

impl Step {
    pub const ALL: [Step; 4] = [Step::Index, Step::Plan, Step::Summary, Step::Build];

    pub fn label(self) -> &'static str {
        match self {
            Step::Index => "Index transcripts",
            Step::Plan => "Plan",
            Step::Summary => "Summary",
            Step::Build => "Build handoff",
        }
    }

    /// Share of the whole run: only an LLM summary takes long.
    pub fn weight(self) -> f64 {
        match self {
            Step::Summary => 0.8,
            Step::Build => 0.1,
            Step::Index | Step::Plan => 0.05,
        }
    }
}

/// Progress of a transfer being prepared.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A step runs: what it does now and how far it is, 0 to 1.
    Run { step: Step, detail: String, frac: f64 },
    /// A step names what it works on, e.g. `Summary of #1–#180`.
    Label { step: Step, label: String },
    Done { step: Step, detail: String },
    /// A problem the transfer gets past, e.g. a summary command that failed.
    Warn { step: Step, text: String },
}

/// What to transfer, and where to.
#[derive(Clone, Debug)]
pub struct TransferSpec {
    pub sid: String,
    pub target: AgentKind,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
    /// Overrides `transfer.max_tokens` for this transfer only.
    pub cap: Option<u64>,
}

/// A prepared transfer: the handoff is built, nothing is written into agent folders yet.
#[derive(Clone, Debug)]
pub struct Ready {
    pub sid: String,
    pub target: AgentKind,
    pub model: String,
    pub effort: String,
    /// `native` or `seeded`.
    pub mode: String,
    pub doc: TransferDoc,
    /// Estimated tokens of the handoff, and the budget it had.
    pub tokens: i64,
    pub budget: i64,
    p: Prepared,
}

/// `1 204`.
fn group(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

/// `118k`, `<1k`.
fn k(n: i64) -> String {
    if n < 1000 { "<1k".into() } else { format!("{}k", (n + 500) / 1000) }
}

/// `14.2 MB`, `310 KB`.
fn size(bytes: u64) -> String {
    if bytes >= 1_000_000 { format!("{:.1} MB", bytes as f64 / 1e6) } else { format!("{} KB", bytes.div_ceil(1000)) }
}

pub(crate) fn resolve_mode(ctx: &Ctx, mode: Option<&str>) -> Result<String> {
    let m = mode.unwrap_or(&ctx.cfg.transfer.mode);
    match m {
        "native" | "auto" => Ok("native".into()),
        "seeded" => Ok("seeded".into()),
        other => bail!("unknown transfer mode '{other}' (native|seeded)"),
    }
}

/// How a session should continue in `target`: resume an up-to-date segment, or transfer into a
/// new session (when `target` is behind or upgrading an older seeded Agy handoff to native).
#[derive(Clone, Debug)]
pub enum Continuation {
    Resume(Box<SegmentRow>),
    Transfer,
}

pub fn decide_continuation(ctx: &Ctx, segs: &[SegmentRow], target: AgentKind, mode: Option<&str>, upgrade_seed: bool) -> Result<Continuation> {
    let standings = crate::standing::standings(&ctx.store, segs)?;
    if let Some(st) = standings.iter().find(|s| s.agent == target && !s.behind()) {
        let seg = &segs[st.seg];
        if !(upgrade_seed && upgrade_agy_seed(ctx, seg, mode)?) {
            return Ok(Continuation::Resume(Box::new(seg.clone())));
        }
    }
    Ok(Continuation::Transfer)
}

/// An existing Agy handoff came through MCP. An explicit native transfer gives it visible chat.
pub(crate) fn upgrade_agy_seed(ctx: &Ctx, seg: &SegmentRow, mode: Option<&str>) -> Result<bool> {
    if seg.agent != AgentKind::Agy || seg.origin == "transferred" || resolve_mode(ctx, mode)? != "native" {
        return Ok(false);
    }
    if seg.covers.is_some() {
        return Ok(true);
    }
    Ok(ctx.store.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM items WHERE segment_id=?1 AND kind='injected'
          AND text LIKE 'This is a continuation of frag session %')", [&seg.id], |r| r.get(0),
    )?)
}

/// Indexes the session's transcripts; returns how many exist and their size in bytes. Stops
/// with `Cancelled` between files once `cancel` is set.
pub(crate) fn refresh_session(ctx: &Ctx, segs: &[SegmentRow], cancel: &AtomicBool) -> Result<(usize, u64)> {
    let noise_res = crate::noise::compile(&ctx.cfg.noise.extra_patterns);
    let (mut files, mut bytes) = (0, 0);
    for s in segs {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow::Error::new(Cancelled));
        }
        let ad = adapters::adapter(s.agent, &ctx.paths);
        let p = PathBuf::from(&s.transcript_path);
        if let Ok(md) = std::fs::metadata(&p) {
            files += 1;
            bytes += md.len();
            crate::ingest::ingest_file_with(&ctx.store, ad.as_ref(), &p, &noise_res)?;
        }
    }
    Ok((files, bytes))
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
            "Turns t{}-t{} are summarized{} below; turns t{}-t{} follow verbatim (the dialog only; tool calls are left out).\n",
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
        h.push_str(&format!("Turns t{}-t{} follow verbatim (the dialog only; tool calls are left out).\n", a.turn, b.turn));
    }
    h.push_str("To look up anything omitted or abridged, use the frag MCP tools (server `frag`): `history_search` (query), `history_show` (turns like \"58\" or \"120-140\"; it lists the tool calls with their outputs), `history_tool_output` (ref like \"t58#2\" from history_show), `history_sessions`. Turn numbers count the session's prompts: tN is the N-th user message. Continue the work from where the previous agent stopped.");
    h
}

fn prepare(ctx: &Ctx, sid: &str, target: AgentKind, model: Option<&str>, mode: Option<&str>, cap: Option<u64>) -> Result<Prepared> {
    let segs = ctx.store.session_segments(sid)?;
    if segs.is_empty() {
        bail!("session has no segments");
    }
    refresh_session(ctx, &segs, &AtomicBool::new(false))?;
    plan(ctx, sid, target, model, mode, cap)
}

/// Plans a transfer from what the store holds (no indexing).
fn plan(ctx: &Ctx, sid: &str, target: AgentKind, model: Option<&str>, mode: Option<&str>, cap: Option<u64>) -> Result<Prepared> {
    let acfg = ctx.cfg.agent(target);
    let model = model.map(str::to_string).unwrap_or_else(|| acfg.default_model.clone());
    adapters::validate_model_effort(Some(&model), None)?;
    let segs = ctx.store.session_segments(sid)?;
    if segs.is_empty() {
        bail!("session has no segments");
    }
    let sess = ctx.store.session(sid)?;
    // Read before the items: an item indexed in between must not count as held.
    let covers = ctx.store.segment_marks(sid)?;
    let items = ctx.store.session_items(sid, false)?;
    let turns = transfer::build_turns(&items);
    if turns.is_empty() {
        bail!("session has no dialog to transfer");
    }
    let ad = adapters::adapter(target, &ctx.paths);
    let window = ad.context_window(&model, acfg);
    let cpt = acfg.chars_per_token;
    let t = &ctx.cfg.transfer;
    let budget = Budget { window, overhead: t.overhead_tokens, pct: t.budget_pct, max_tokens: cap.unwrap_or(t.max_tokens) }.tokens();
    let cwd = if sess.cwd.is_empty() {
        std::env::current_dir()?.to_string_lossy().into_owned()
    } else {
        sess.cwd
    };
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
        covers,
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
        match ctx.store.cached_summary(sid, summary_key(&p.turns[..p.plan.full_from]), "llm")? {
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

/// The summary of the older turns, reporting progress: the agent's own compaction summary, a
/// cached or fresh LLM summary, or none (the digest then stands alone). Returns the summary and
/// the header note that introduces it.
fn pick_summary(ctx: &Ctx, sid: &str, p: &Prepared, on: &mut dyn FnMut(Event), cancel: &AtomicBool) -> Result<(Option<String>, String)> {
    let step = Step::Summary;
    if p.plan.full_from == 0 {
        on(Event::Done { step, detail: "not needed, everything fits the budget".into() });
        return Ok((None, String::new()));
    }
    let older = &p.turns[..p.plan.full_from];
    let upto = older.last().unwrap().turn;
    on(Event::Label { step, label: format!("Summary of #{}–#{}", older[0].turn.clamp(1, upto.max(1)), upto) });
    if let Some(c) = &p.compact {
        on(Event::Done { step, detail: "Claude's own compaction summary".into() });
        return Ok((Some(c.clone()), "The summary below is the previous agent's own compaction summary.\n".into()));
    }
    let key = summary_key(older);
    if let Some((text, model)) = ctx.store.cached_summary(sid, key, "llm")? {
        on(Event::Done { step, detail: format!("cached from an earlier transfer{}", model.map(|m| format!(" ({m})")).unwrap_or_default()) });
        return Ok((Some(text), LLM_NOTE.into()));
    }
    let dialog = transfer::dialog_text(older);
    if dialog.trim().is_empty() {
        on(Event::Done { step, detail: "nothing to summarize".into() });
        return Ok((None, String::new()));
    }
    let mut label = String::new();
    let made = summary::summarize(&dialog, &ctx.paths, &ctx.cfg, cancel, &mut |ev| match ev {
        Live::Start(l) => {
            on(Event::Run { step, detail: format!("{l} · starting"), frac: 0.0 });
            label = l;
        }
        // Streaming: first the model reads the dialog (up to 15 % of the step), then the bar
        // follows the written tokens.
        Live::Progress { chars: Some(0), elapsed } => {
            let s = elapsed.as_secs_f64();
            on(Event::Run { step, detail: format!("{label} · reading the dialog · {s:.0} s"), frac: 0.15 * (1.0 - (-s / 8.0).exp()) });
        }
        Live::Progress { chars: Some(chars), .. } => {
            let tokens = chars / 4;
            let frac = 0.15 + 0.82 * (tokens as f64 / SUMMARY_TOKENS as f64).min(1.0);
            on(Event::Run { step, detail: format!("{label} · {} of ~{} tokens", group(tokens), group(SUMMARY_TOKENS)), frac });
        }
        Live::Progress { chars: None, elapsed } => {
            // A command that does not stream: the bar follows the time, slower and slower.
            let s = elapsed.as_secs_f64();
            on(Event::Run { step, detail: format!("{label} · {s:.0} s"), frac: (1.0 - (-s / 20.0).exp()).min(0.95) });
        }
        Live::Failed { label: l, error } => on(Event::Warn { step, text: format!("{l} failed: {error}") }),
    })?;
    match made {
        Some(s) => {
            ctx.store.put_summary(sid, key, "llm", Some(&s.model), &s.text)?;
            on(Event::Done { step, detail: format!("{label} · {} tokens", group(s.text.chars().count() / 4)) });
            Ok((Some(s.text), LLM_NOTE.into()))
        }
        None => {
            on(Event::Warn { step, text: "no model summary; the older prompts go in as a short digest".into() });
            on(Event::Done { step, detail: "digest only".into() });
            Ok((None, "No model summary is available; only a digest is given.\n".into()))
        }
    }
}

fn build_doc(sid: &str, target: AgentKind, p: &Prepared, summary: Option<&str>, note: &str) -> TransferDoc {
    let head = header(p, sid, target, &p.plan, note);
    let dig = (p.plan.full_from > 0).then(|| transfer::digest(&p.turns[..p.plan.full_from])).flatten();
    transfer::render(&p.turns, &p.plan, &RenderInput { header: &head, summary, digest: dig.as_deref(), target, title: &p.title, cwd: &p.cwd })
}

/// `effort` when the model takes it, else the model's own default. A remembered effort can
/// belong to another model (e.g. a pinned `default_model`).
fn supported_effort(ctx: &Ctx, target: AgentKind, model: &str, effort: &str) -> String {
    let list = adapters::adapter(target, &ctx.paths).models(ctx.cfg.agent(target));
    match crate::tui::app::find_model(&list, model, effort).map(|i| &list[i]) {
        Some(m) if !m.efforts.is_empty() && !m.efforts.iter().any(|e| e == effort) => {
            m.default_effort.clone().or_else(|| m.efforts.last().cloned()).unwrap_or_else(|| effort.to_string())
        }
        _ => effort.to_string(),
    }
}

/// Prepares a transfer step by step (index, plan, summary, handoff) and reports each step to
/// `on`. Writes nothing into agent folders; stops with `Cancelled` once `cancel` is set.
pub fn prepare_transfer(ctx: &Ctx, spec: &TransferSpec, on: &mut dyn FnMut(Event), cancel: &AtomicBool) -> Result<Ready> {
    let acfg = ctx.cfg.agent(spec.target);
    let model = spec.model.as_deref().unwrap_or(&acfg.default_model);
    // An effort given explicitly is validated as is; a remembered one may belong to another model.
    let effort = match spec.effort.as_deref() {
        Some(e) => e.to_string(),
        None => supported_effort(ctx, spec.target, model, &acfg.default_effort),
    };
    adapters::validate_model_effort(Some(model), Some(&effort))?;
    let stop = || if cancel.load(Ordering::Relaxed) { Err(anyhow::Error::new(Cancelled)) } else { Ok(()) };
    on(Event::Run { step: Step::Index, detail: String::new(), frac: 0.0 });
    let segs = ctx.store.session_segments(&spec.sid)?;
    if segs.is_empty() {
        bail!("session has no segments");
    }
    stop()?;
    let (files, bytes) = refresh_session(ctx, &segs, cancel)?;
    let noun = if files == 1 { "file" } else { "files" };
    on(Event::Done { step: Step::Index, detail: format!("{files} {noun} · {}", size(bytes)) });
    stop()?;
    on(Event::Run { step: Step::Plan, detail: String::new(), frac: 0.0 });
    let p = plan(ctx, &spec.sid, spec.target, spec.model.as_deref(), spec.mode.as_deref(), spec.cap)?;
    on(Event::Done { step: Step::Plan, detail: transfer::describe(&p.turns, &p.plan) });
    stop()?;
    let (summary, note) = pick_summary(ctx, &spec.sid, &p, on, cancel)?;
    stop()?;
    on(Event::Run { step: Step::Build, detail: String::new(), frac: 0.0 });
    let doc = build_doc(&spec.sid, spec.target, &p, summary.as_deref(), &note);
    let tokens = est_tokens(doc.messages.iter().map(|(_, t)| t.chars().count() as i64).sum(), p.cpt);
    let n = doc.messages.len();
    on(Event::Done { step: Step::Build, detail: format!("{n} {} · ≈ {} of {} tokens", if n == 1 { "message" } else { "messages" }, k(tokens), k(p.plan.budget)) });
    Ok(Ready {
        sid: spec.sid.clone(),
        target: spec.target,
        model: p.model.clone(),
        effort: effort.clone(),
        mode: p.mode.clone(),
        doc,
        tokens,
        budget: p.plan.budget,
        p,
    })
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

#[allow(clippy::too_many_arguments)]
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
    if launch::is_session_active(&ctx.paths, sid) {
        bail!("session is already open in another frag window");
    }
    let spec = TransferSpec { sid: sid.to_string(), target, model, effort, mode, cap };
    let never = AtomicBool::new(false);
    let r = prepare_transfer(
        ctx,
        &spec,
        &mut |e| match e {
            Event::Label { label, .. } => eprintln!("frag: {} ...", label.to_lowercase()),
            Event::Warn { text, .. } => eprintln!("frag: {text}"),
            _ => {}
        },
        &never,
    )?;
    launch_prepared(ctx, &r, print)
}

/// Agy's seeded handoff belongs to one launch. Its MCP server leaves a receipt per page.
#[derive(Clone, Debug)]
pub struct AgySeed {
    pub id: uuid::Uuid,
    dir: PathBuf,
    pages: usize,
}

pub(crate) fn agy_seed_dir(paths: &crate::config::Paths, sid: &str, id: uuid::Uuid) -> PathBuf {
    paths.transfers.join(format!("{sid}.{id}.agy"))
}

impl AgySeed {
    pub fn complete(&self) -> bool {
        (0..self.pages).all(|page| self.dir.join(format!("{page}.read")).is_file())
    }
}

struct RemoveSeed(PathBuf);

impl Drop for RemoveSeed {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Writes a prepared transfer (a new native session, or frag's pages for a seeded start) and
/// launches the target agent.
pub fn launch_prepared(ctx: &Ctx, r: &Ready, print: Option<String>) -> Result<LaunchOutcome> {
    launch_prepared_with_pty(ctx, r, print, None, None)
}

pub fn launch_prepared_with_pty(
    ctx: &Ctx,
    r: &Ready,
    print: Option<String>,
    pty: Option<launch::PtyHooks<'_>>,
    workspace_reservation: Option<&launch::ActiveSessionLock>,
) -> Result<LaunchOutcome> {
    launch::with_session_lock(ctx, &r.sid, workspace_reservation, || launch_prepared_locked(ctx, r, print, pty))
}

fn launch_prepared_locked(
    ctx: &Ctx,
    r: &Ready,
    print: Option<String>,
    pty: Option<launch::PtyHooks<'_>>,
) -> Result<LaunchOutcome> {
    adapters::validate_model_effort(Some(&r.model), Some(&r.effort))?;
    let (sid, target, p) = (r.sid.as_str(), r.target, &r.p);
    still_current(ctx, sid, p)?;
    let model = Some(r.model.clone());
    let effort = Some(r.effort.clone()).filter(|e| !e.is_empty());
    let cwd = PathBuf::from(&p.cwd);
    let last = p.segs.last().context("session has no segments")?;
    if r.mode == "native" {
        let ad = adapters::adapter(target, &ctx.paths);
        let w = ad.write_native(&r.doc)?;
        let tx = ctx.store.immediate_tx()?;
        register_native(ctx, ad.as_ref(), sid, target, p, &w, &last.id, effort.as_deref())?;
        // A concurrent index scan can only see the file after its import offset is committed.
        tx.commit()?;
        if let Err(error) = w.publish() {
            let tx = ctx.store.immediate_tx()?;
            tx.execute("DELETE FROM ingest_state WHERE path=?1", [w.path.to_string_lossy().as_ref()])?;
            tx.execute("DELETE FROM segments WHERE id=?1", [crate::store::segment_id(target, &w.native_id)])?;
            ctx.store.touch_session(sid)?;
            tx.commit()?;
            return Err(error);
        }
        if pty.is_none() {
            eprintln!("frag: wrote native {target} session {} ({} bytes)", w.native_id, w.bytes);
        }
        let spec = LaunchSpec {
            session_id: sid.to_string(),
            agent: target,
            cwd,
            model,
            effort,
            resume_native: Some(w.native_id.clone()),
            print: print.is_some(),
            prompt: print,
            covers: None,
            agy_seed: None,
        };
        return launch::launch_locked(ctx, &spec, pty);
    }
    // Seeded: pages for `history_transfer`, then a fresh target session.
    let pages = paginate(&r.doc, p.cpt);
    std::fs::create_dir_all(&ctx.paths.transfers)?;
    let (agy_seed, _cleanup, file) = if target == AgentKind::Agy {
        let id = uuid::Uuid::new_v4();
        let dir = agy_seed_dir(&ctx.paths, sid, id);
        std::fs::create_dir(&dir)?;
        let file = dir.join("pages.json");
        (Some(AgySeed { id, dir: dir.clone(), pages: pages.len() }), Some(RemoveSeed(dir)), file)
    } else {
        (None, None, ctx.paths.transfers.join(format!("{sid}.pages.json")))
    };
    if agy_seed.is_some() {
        use std::io::Write;
        crate::adapters::create_private(&file)?.write_all(serde_json::to_string(&pages)?.as_bytes())?;
    } else {
        std::fs::write(&file, serde_json::to_string(&pages)?)?;
    }
    if pty.is_none() {
        eprintln!("frag: seeded transfer: {} page(s) in {}", pages.len(), file.display());
    }
    let tool = match target {
        AgentKind::Claude => "mcp__frag__history_transfer",
        AgentKind::Codex | AgentKind::Agy => "history_transfer (MCP server `frag`)",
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
        // The agent loads the pages: what they hold is what its new session holds.
        covers: Some(p.covers.clone()),
        agy_seed,
    };
    launch::launch_locked(ctx, &spec, pty)
}

/// A prepared transfer is written only while it is what the user saw: the session still
/// exists, is not in the trash, and holds the segments, prompts and replies the run prepared
/// (after indexing what was written since).
fn still_current(ctx: &Ctx, sid: &str, p: &Prepared) -> Result<()> {
    let s = ctx.store.session(sid).context("the session is gone; nothing was written")?;
    if s.status == "trashed" {
        bail!("the session went to the trash meanwhile; nothing was written");
    }
    refresh_session(ctx, &ctx.store.session_segments(sid)?, &AtomicBool::new(false))?;
    let key = |v: &[SegmentRow]| v.iter().map(|g| (g.id.clone(), g.turns, g.items_count)).collect::<Vec<_>>();
    if key(&ctx.store.session_segments(sid)?) != key(&p.segs) {
        bail!("the session changed since the transfer was prepared; nothing was written, run it again");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn register_native(
    ctx: &Ctx,
    ad: &dyn Adapter,
    sid: &str,
    target: AgentKind,
    p: &Prepared,
    w: &adapters::NativeWrite,
    from: &str,
    effort: Option<&str>,
) -> Result<()> {
    let path_s = w.path.to_string_lossy().into_owned();
    let meta = SegmentMeta {
        native_id: Some(w.native_id.clone()),
        cwd: Some(p.cwd.clone()),
        title: Some(p.title.clone()),
        model: Some(p.model.clone()),
        // Continue reuses it when this segment is caught up later.
        effort: effort.map(str::to_string),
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
    ctx.store.mark_transferred(&seg_id, Some(from), w.import_offset as i64)?;
    ctx.store.set_covers(&seg_id, &p.covers)?;
    let md = std::fs::metadata(w.file()).with_context(|| format!("stat {path_s}"))?;
    ctx.store.put_ingest_state(&IngestState {
        path: path_s,
        agent: ad.kind(),
        inode: md.ino() as i64,
        size: md.len() as i64,
        offset: w.import_offset as i64,
        mtime: md.mtime() * 1000 + md.mtime_nsec() / 1_000_000,
    })?;
    ctx.store.attach_segment(&seg_id, sid)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_formats() {
        assert_eq!(group(1204), "1 204");
        assert_eq!(group(999), "999");
        assert_eq!(group(1_234_567), "1 234 567");
        assert_eq!(size(14_200_000), "14.2 MB");
        assert_eq!(size(310_400), "311 KB");
        assert_eq!(k(118_400), "118k");
    }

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

    #[test]
    fn prepare_transfer_and_plan_reject_invalid_model_and_effort_early() {
        let d = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            paths: crate::config::Paths::with_home(d.path()),
            cfg: crate::config::Config::default(),
            store: crate::store::Store::open_in_memory().unwrap(),
        };
        let never = AtomicBool::new(false);
        let mut events = Vec::new();
        let bad_model = TransferSpec {
            sid: "nonexistent".into(),
            target: AgentKind::Codex,
            model: Some("--bad".into()),
            effort: None,
            mode: None,
            cap: None,
        };
        let err = prepare_transfer(&ctx, &bad_model, &mut |e| events.push(e), &never).unwrap_err();
        assert!(err.to_string().contains("invalid model"), "{err:#}");
        assert!(events.is_empty(), "must fail before indexing/planning starts");

        let bad_effort = TransferSpec {
            sid: "nonexistent".into(),
            target: AgentKind::Codex,
            model: None,
            effort: Some("bad;effort".into()),
            mode: None,
            cap: None,
        };
        let err = prepare_transfer(&ctx, &bad_effort, &mut |e| events.push(e), &never).unwrap_err();
        assert!(err.to_string().contains("invalid effort"), "{err:#}");
        assert!(events.is_empty());

        let err = plan(&ctx, "nonexistent", AgentKind::Codex, Some("-x"), None, None).unwrap_err();
        assert!(err.to_string().contains("invalid model"), "{err:#}");
    }
}
