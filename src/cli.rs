//! Non-interactive commands: index, ls, search, show, archive, reopen, attach.

use crate::config::{self, Config, Paths};
use crate::adapters;
use crate::ingest;
use crate::launch::{self, LaunchSpec, PLACEHOLDER_TITLE};
use crate::memory::{self, MemoryTier, QueryOpts};
use crate::render;
use crate::trash;
use crate::workspace::{self, JoinOpts, PublishNoteInput, ShareSessionOpts};
use crate::model::{AgentKind, ItemKind, est_tokens, now_ms};
use crate::store::{SegmentRow, SessionFilter, SessionRow, Store, Visibility};
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

pub struct Ctx {
    pub paths: Paths,
    pub cfg: Config,
    pub store: Store,
}

impl Ctx {
    pub fn open() -> Result<Self> {
        let paths = Paths::from_env()?;
        paths.ensure()?;
        let mut cfg = Config::load(&paths)?;
        let store = Store::open(&paths.db)?;
        cfg.apply_last_used(&store, &paths);
        Ok(Ctx { paths, cfg, store })
    }

    /// A second handle on the same database, for work on another thread; `None` for an
    /// in-memory store, which cannot be shared (tests).
    pub fn reopen(&self) -> Option<Result<Ctx>> {
        let path = self.store.path()?.to_path_buf();
        Some(Store::open(&path).map(|store| Ctx { paths: self.paths.clone(), cfg: self.cfg.clone(), store }))
    }

    /// Incremental ingest; cheap when nothing changed. Per-file errors go to stderr.
    pub fn refresh(&mut self) -> Result<()> {
        let rep = ingest::run(&self.store, &self.paths, &self.cfg, false)?;
        self.cfg.apply_last_used(&self.store, &self.paths);
        for e in rep.errors.iter().take(3) {
            eprintln!("frag: index warning: {e}");
        }
        Ok(())
    }
}

pub fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

pub fn home_rel(paths: &Paths, cwd: &str) -> String {
    let home = paths.home.to_string_lossy();
    match cwd.strip_prefix(home.as_ref()) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => cwd.to_string(),
    }
}

/// Text for the terminal: control characters other than newline and tab are shown escaped, so
/// a transcript cannot move the cursor, retitle the window or set the clipboard.
pub fn plain(s: &str) -> std::borrow::Cow<'_, str> {
    let bad = |c: char| c.is_control() && c != '\n' && c != '\t';
    if !s.chars().any(bad) {
        return std::borrow::Cow::Borrowed(s);
    }
    std::borrow::Cow::Owned(s.chars().map(|c| if bad(c) { format!("\\u{{{:x}}}", c as u32) } else { c.to_string() }).collect())
}

pub fn truncate(s: &str, max: usize) -> String {
    let flat: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    if flat.chars().count() <= max {
        flat
    } else {
        let mut t: String = flat.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

pub fn relative_time(ms: Option<i64>, now: i64) -> String {
    let Some(ms) = ms else { return "-".into() };
    let s = ((now - ms) / 1000).max(0);
    match s {
        0..=59 => "now".into(),
        60..=3599 => format!("{}m ago", s / 60),
        3600..=86399 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

pub fn chain_str(chain: &[AgentKind]) -> String {
    chain.iter().map(|a| a.short().to_string()).collect::<Vec<_>>().join("→")
}

pub fn size_tokens(cfg: &Config, s: &SessionRow) -> i64 {
    let cpt = s.chain.last().map(|a| cfg.agent(*a).chars_per_token).unwrap_or(3.0);
    est_tokens(s.dialog_chars + s.marker_chars, cpt)
}

pub fn index(full: bool) -> Result<()> {
    let ctx = Ctx::open()?;
    let r = ingest::run(&ctx.store, &ctx.paths, &ctx.cfg, full)?;
    println!(
        "files: {} seen, {} changed, {} skipped | items: +{} | unknown records: {} | errors: {} | {:.2}s",
        r.files_seen,
        r.files_changed,
        r.files_skipped,
        r.items_inserted,
        r.unknown_records,
        r.errors.len(),
        r.elapsed.as_secs_f64()
    );
    for e in r.errors.iter().take(10) {
        eprintln!("error: {e}");
    }
    Ok(())
}

fn normalize_ls_workspace(cfg: &Config, workspace: Option<&str>) -> Option<String> {
    let clean = workspace.map(str::trim).filter(|w| !w.is_empty())?;
    if clean.eq_ignore_ascii_case("all") {
        return None;
    }
    if clean.eq_ignore_ascii_case("personal") {
        return Some("personal".to_string());
    }
    if let Some(ws_cfg) = cfg
        .workspaces
        .remote
        .iter()
        .find(|w| w.name.eq_ignore_ascii_case(clean))
    {
        return Some(ws_cfg.name.clone());
    }
    Some(clean.to_string())
}

pub fn ls(agent: Option<String>, cwd: Option<String>, workspace: Option<String>, all: bool, json: bool) -> Result<()> {
    let mut ctx = Ctx::open()?;
    if let Err(e) = trash::purge_expired(&ctx.store, &ctx.paths, &ctx.cfg) {
        eprintln!("frag: trash purge failed: {e:#}");
    }
    ctx.refresh()?;
    let agent = match agent {
        Some(a) => Some(AgentKind::parse(&a).with_context(|| format!("unknown agent '{a}' (claude|codex|agy)"))?),
        None => None,
    };
    let cwd_prefix = cwd.map(|c| match c.strip_prefix('~') {
        Some(rest) => format!("{}{}", ctx.paths.home.display(), rest),
        None => c,
    });
    let workspace = normalize_ls_workspace(&ctx.cfg, workspace.as_deref());
    let (statuses, visibility) = if all {
        (vec!["active".to_string(), "archived".to_string()], Visibility::Any)
    } else {
        (vec![], Visibility::Shown)
    };
    let rows = ctx.store.list_sessions(&SessionFilter { agent, cwd_prefix, statuses, visibility, workspace, ..Default::default() })?;
    let now = now_ms();
    if json {
        let v: Vec<_> = rows
            .iter()
            .map(|s| {
                json!({
                    "id": s.id, "title": s.title, "cwd": s.cwd, "status": s.status, "origin": s.origin,
                    "workspace": s.workspace, "share_mode": s.share_mode,
                    "chain": s.chain.iter().map(|a| a.as_str()).collect::<Vec<_>>(),
                    "turns": s.turns, "approx_tokens": size_tokens(&ctx.cfg, s),
                    "last_activity_at": s.last_activity_at, "hidden": s.hidden,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    for s in &rows {
        let mut marks = String::new();
        if s.status != "active" {
            marks.push_str(&format!("  [{}]", s.status));
        }
        if let Some(h) = &s.hidden {
            marks.push_str(&format!("  [hidden: {h}]"));
        }
        println!(
            "{:<8}  {:<5} {:<40}  {:<32} {:>4}t {:>9}  {}{marks}",
            short(&s.id),
            chain_str(&s.chain),
            truncate(&s.title, 40),
            truncate(&home_rel(&ctx.paths, &s.cwd), 32),
            s.turns,
            format!("~{}k tok", (size_tokens(&ctx.cfg, s) + 500) / 1000),
            relative_time(s.last_activity_at.or(Some(s.updated_at)), now)
        );
    }
    Ok(())
}

/// `all`: also search sessions hidden by the curation rules (always when `session` is given).
pub fn search(query: Vec<String>, session: Option<String>, all: bool, json: bool) -> Result<()> {
    let mut ctx = Ctx::open()?;
    ctx.refresh()?;
    let sid = session.map(|s| ctx.store.resolve_session(&s)).transpose()?;
    let hits = ctx.store.search(&query.join(" "), sid.as_deref(), 50, all || sid.is_some())?;
    if json {
        let v: Vec<_> = hits
            .iter()
            .map(|h| json!({"session": h.session_id, "title": h.session_title, "turn": h.turn, "kind": h.kind.as_str(), "snippet": h.snippet}))
            .collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    for h in &hits {
        println!("{:<8}  t{:<4} {:<9} {}", short(&h.session_id), h.turn, h.kind.as_str(), truncate(&h.snippet, 160));
    }
    Ok(())
}

fn parse_turns(s: &str) -> Result<(i64, i64)> {
    let bad = || anyhow::anyhow!("bad --turns '{s}' (use N, A-B, A- or -B)");
    match s.split_once('-') {
        None => {
            let n: i64 = s.trim().parse().map_err(|_| bad())?;
            Ok((n, n))
        }
        Some((a, b)) => {
            let lo = if a.trim().is_empty() { 0 } else { a.trim().parse().map_err(|_| bad())? };
            let hi = if b.trim().is_empty() { i64::MAX } else { b.trim().parse().map_err(|_| bad())? };
            Ok((lo, hi))
        }
    }
}

pub fn show(session: String, turns: Option<String>, tools: bool) -> Result<()> {
    let mut ctx = Ctx::open()?;
    ctx.refresh()?;
    let sid = ctx.store.resolve_session(&session)?;
    let s = ctx.store.session(&sid)?;
    let (lo, hi) = match &turns {
        Some(t) => parse_turns(t)?,
        None => (0, i64::MAX),
    };
    println!("# {} {} [{}] {}", short(&s.id), plain(&s.title), chain_str(&s.chain), plain(&home_rel(&ctx.paths, &s.cwd)));
    for it in ctx.store.session_items(&sid, tools)? {
        if it.turn < lo || it.turn > hi {
            continue;
        }
        let text = plain(it.text.as_deref().unwrap_or(""));
        match it.kind {
            ItemKind::User => println!("t{} user: {}", it.turn, text),
            ItemKind::Assistant => println!("t{} {}: {}", it.turn, it.agent.as_str(), text),
            ItemKind::CompactSummary if tools => println!("[t{} compact summary, {} chars]", it.turn, text.chars().count()),
            ItemKind::Tool if tools => {
                println!("[t{} {}]", it.turn, plain(it.marker.as_deref().unwrap_or(it.tool_name.as_deref().unwrap_or("tool"))));
                if let Some(out) = it.tool_output.as_deref().filter(|o| !o.is_empty()) {
                    let cut: String = out.chars().take(2000).collect();
                    let cut = plain(&cut);
                    let more = if out.chars().count() > 2000 { "\n  …(truncated)" } else { "" };
                    let err = if it.tool_error == Some(true) { " (error)" } else { "" };
                    println!("  output{err}:\n{}{more}", cut.lines().map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n"));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn set_status(session: String, status: &str) -> Result<()> {
    let ctx = Ctx::open()?;
    let sid = ctx.store.resolve_session(&session)?;
    ctx.store.set_status(&sid, status)?;
    println!("{} -> {status}", short(&sid));
    Ok(())
}

pub fn rename(session: String, title: String) -> Result<()> {
    let ctx = Ctx::open()?;
    let sid = ctx.store.resolve_session(&session)?;
    let clean = ctx.store.rename_session(&sid, &title)?;
    println!("{} -> {}", short(&sid), plain(&clean));
    Ok(())
}

pub fn attach(segment: String, session: String) -> Result<()> {
    let ctx = Ctx::open()?;
    let sid = ctx.store.resolve_session(&session)?;
    let mut st = ctx
        .store
        .conn
        .prepare("SELECT id FROM segments WHERE id = ?1 OR native_id LIKE ?1 || '%' LIMIT 3")?;
    let ids: Vec<String> = st.query_map([&segment], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let seg = match ids.len() {
        0 => bail!("no segment matches '{segment}'"),
        1 => ids.into_iter().next().unwrap(),
        _ => bail!("'{segment}' is ambiguous; use agent:native-id"),
    };
    ctx.store.attach_segment(&seg, &sid)?;
    println!("attached {seg} to {}", short(&sid));
    Ok(())
}


fn parse_agent(a: &str) -> Result<AgentKind> {
    AgentKind::parse(a).with_context(|| format!("unknown agent '{a}' (claude|codex|agy)"))
}

fn print_outcome(sid: &str, out: &launch::LaunchOutcome) {
    if let Some(text) = &out.stdout {
        print!("{}", plain(text));
        if !text.ends_with('\n') {
            println!();
        }
    }
    println!("session {sid}");
    match (&out.native_id, &out.segment_id) {
        (Some(n), Some(seg)) => println!("linked {seg} (native {n})"),
        _ => eprintln!("frag: warning: no native transcript found for this launch"),
    }
}

/// Creates the frag session and the launch spec of a brand-new native session (personal workspace).
pub fn new_spec(
    ctx: &Ctx,
    kind: AgentKind,
    model: Option<String>,
    effort: Option<String>,
    cwd: PathBuf,
    title: Option<&str>,
    print: Option<String>,
) -> Result<(String, LaunchSpec)> {
    new_spec_in(ctx, kind, model, effort, cwd, title, print, "personal", None)
}

/// Creates the frag session and the launch spec of a brand-new native session in a workspace.
#[allow(clippy::too_many_arguments)]
pub fn new_spec_in(
    ctx: &Ctx,
    kind: AgentKind,
    model: Option<String>,
    effort: Option<String>,
    cwd: PathBuf,
    title: Option<&str>,
    print: Option<String>,
    workspace: &str,
    share: Option<&str>,
) -> Result<(String, LaunchSpec)> {
    let acfg = ctx.cfg.agent(kind);
    let model = model.unwrap_or_else(|| acfg.default_model.clone());
    let effort = effort.unwrap_or_else(|| acfg.default_effort.clone());
    adapters::validate_model_effort(Some(&model), Some(&effort))?;

    let ws_trimmed = workspace.trim();
    let (ws_name, share_mode) = if ws_trimmed.is_empty() || ws_trimmed.eq_ignore_ascii_case("personal") {
        let sm = share.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("private");
        if !sm.eq_ignore_ascii_case("private") {
            bail!("--share {sm} requires a remote --workspace");
        }
        ("personal".to_string(), "private".to_string())
    } else {
        let ws_cfg = ctx
            .cfg
            .workspaces
            .remote
            .iter()
            .find(|w| w.name.eq_ignore_ascii_case(ws_trimmed))
            .with_context(|| {
                format!("remote workspace '{ws_trimmed}' is not configured (run `frag workspace join` first)")
            })?;
        let is_writable = matches!(
            config::AccessRole::parse(&ws_cfg.role),
            Some(config::AccessRole::Rw | config::AccessRole::Admin)
        );
        let sm = match share.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                let lower = raw.to_ascii_lowercase();
                if !matches!(lower.as_str(), "rw" | "ro" | "private") {
                    bail!("invalid --share mode '{raw}' (expected rw, ro, or private)");
                }
                if lower != "private" && !is_writable {
                    bail!(
                        "workspace '{}' has read-only (ro) role; use --share private",
                        ws_cfg.name
                    );
                }
                lower
            }
            None => {
                if is_writable {
                    "rw".to_string()
                } else {
                    "private".to_string()
                }
            }
        };
        (ws_cfg.name.clone(), sm)
    };

    let sid = ctx.store.create_session_in(
        title.unwrap_or(PLACEHOLDER_TITLE),
        &cwd.to_string_lossy(),
        "frag",
        &ws_name,
        &share_mode,
    )?;
    if title.is_some_and(|t| !t.trim().is_empty()) {
        ctx.store.set_named(&sid)?;
    }
    let spec = LaunchSpec {
        session_id: sid.clone(),
        agent: kind,
        cwd,
        model: Some(model),
        effort: Some(effort),
        resume_native: None,
        print: print.is_some(),
        prompt: print,
        covers: None,
        agy_seed: None,
    };
    Ok((sid, spec))
}

#[allow(clippy::too_many_arguments)]
pub fn new(
    agent: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    cwd: Option<PathBuf>,
    title: Option<String>,
    print: Option<String>,
    workspace: String,
    share: Option<String>,
) -> Result<()> {
    let ctx = Ctx::open()?;
    let kind = match agent {
        Some(agent) => parse_agent(&agent)?,
        None => AgentKind::ALL.into_iter().find(|&agent| ctx.cfg.agent_enabled(agent)).context("no agent configured")?,
    };
    let cwd = match cwd {
        Some(c) => c.canonicalize().with_context(|| format!("cwd {}", c.display()))?,
        None => std::env::current_dir()?,
    };
    let (sid, spec) = new_spec_in(&ctx, kind, model, effort, cwd, title.as_deref(), print, &workspace, share.as_deref())?;
    let res = launch::launch(&ctx, &spec);
    finish(&ctx, &sid, res)
}

/// Cleans up after a launch: removes a frag session that never got a segment.
pub fn finish_quiet(ctx: &Ctx, sid: &str, res: Result<launch::LaunchOutcome>) -> Result<launch::LaunchOutcome> {
    let empty = ctx.store.session_segments(sid).map(|s| s.is_empty()).unwrap_or(false);
    match res {
        Ok(mut out) => {
            if empty {
                // Nothing was said: an agent writes its transcript with the first prompt.
                ctx.store.purge_session(sid)?;
                out.discarded = true;
            }
            Ok(out)
        }
        Err(e) => {
            if empty {
                let _ = ctx.store.purge_session(sid);
            }
            Err(e)
        }
    }
}

/// Prints the outcome after `finish_quiet`.
fn finish(ctx: &Ctx, sid: &str, res: Result<launch::LaunchOutcome>) -> Result<()> {
    report(sid, finish_quiet(ctx, sid, res)?);
    Ok(())
}

/// Prints what a launch left.
fn report(sid: &str, out: launch::LaunchOutcome) {
    if out.discarded {
        eprintln!("frag: nothing was said, so no session was kept");
        return;
    }
    print_outcome(sid, &out);
    if !out.success {
        eprintln!("frag: the agent exited with an error");
    }
}

/// Launch spec that continues one segment of a session.
pub fn resume_spec(sid: &str, seg: &SegmentRow, model: Option<String>, effort: Option<String>, print: Option<String>) -> LaunchSpec {
    // A resumed segment keeps its own model and effort, not the agent home's defaults.
    let model = model.or_else(|| seg.model.clone().filter(|m| !m.is_empty() && !m.starts_with('<')));
    let effort = effort.or_else(|| seg.effort.clone().filter(|e| !e.is_empty()));
    LaunchSpec {
        session_id: sid.to_string(),
        agent: seg.agent,
        cwd: PathBuf::from(&seg.cwd),
        model,
        effort,
        resume_native: Some(seg.native_id.clone()),
        print: print.is_some(),
        prompt: print,
        covers: None,
        agy_seed: None,
    }
}

/// Resumes one segment of a session. A continuation that happened moves the segment to the end
/// (attaching it to its own session), after the segments it is up to date with.
pub fn resume_segment(
    ctx: &Ctx,
    sid: &str,
    seg: &SegmentRow,
    model: Option<String>,
    effort: Option<String>,
    print: Option<String>,
) -> Result<launch::LaunchOutcome> {
    launch::with_session_lock(ctx, sid, None, || {
        resume_segment_locked(ctx, sid, seg, &resume_spec(sid, seg, model, effort, print), None)
    })
}

pub(crate) fn resume_segment_locked(
    ctx: &Ctx,
    sid: &str,
    seg: &SegmentRow,
    spec: &LaunchSpec,
    pty: Option<launch::PtyHooks<'_>>,
) -> Result<launch::LaunchOutcome> {
    let out = finish_quiet(ctx, sid, launch::launch_locked(ctx, spec, pty))?;
    let now = ctx.store.segment(&seg.id)?;
    if now.is_some_and(|s| s.session_id.as_deref() == Some(sid) && (out.success || s.turns > seg.turns)) {
        ctx.store.attach_segment(&seg.id, sid)?;
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub fn resume(
    session: String,
    agent: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    print: Option<String>,
    dry_run: bool,
    budget: Option<u64>,
) -> Result<()> {
    adapters::validate_model_effort(model.as_deref(), effort.as_deref())?;
    let mut ctx = Ctx::open()?;
    ctx.refresh()?;
    let sid = ctx.store.resolve_session(&session)?;
    let s = ctx.store.session(&sid)?;
    if s.status == "trashed" {
        bail!("session is in the trash; run `frag reopen {}` first", short(&sid));
    }
    let segs = ctx.store.session_segments(&sid)?;
    let standings = crate::standing::standings(&ctx.store, &segs)?;
    let target = match &agent {
        Some(a) => parse_agent(a)?,
        // The agent the session went on in last.
        None => standings.first().map(|s| s.agent).context("session has no segments")?,
    };
    let current = match crate::transfer_run::decide_continuation(&ctx, &segs, target, mode.as_deref(), agent.is_some() || mode.is_some())? {
        crate::transfer_run::Continuation::Resume(seg) => Some(seg),
        crate::transfer_run::Continuation::Transfer => None,
    };
    if dry_run {
        match &current {
            Some(seg) => println!("{} is up to date: resumes its session {}", target.name(), seg.native_id),
            None => println!("{}", crate::transfer_run::preview(&ctx, &sid, target, model.as_deref(), mode.as_deref(), budget)?.text()),
        }
        return Ok(());
    }
    let Some(seg) = current else {
        let pv = crate::transfer_run::preview(&ctx, &sid, target, model.as_deref(), mode.as_deref(), budget)?;
        eprintln!("{}", pv.text());
        return transfer_and_launch(&ctx, &sid, target, model, effort, mode, print, budget);
    };
    report(&sid, resume_segment(&ctx, &sid, &seg, model, effort, print)?);
    Ok(())
}

/// Cross-agent continuation (SPEC §10): preview, native write or seeded pages, launch.
#[allow(clippy::too_many_arguments)]
pub fn transfer_and_launch(
    ctx: &Ctx,
    session_id: &str,
    target: AgentKind,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    print: Option<String>,
    budget: Option<u64>,
) -> Result<()> {
    let res = crate::transfer_run::transfer_and_launch(ctx, session_id, target, model, effort, mode, print, budget);
    finish(ctx, session_id, res)
}

pub fn render_cmd() -> Result<()> {
    let ctx = Ctx::open()?;
    let r = render::render(&ctx.paths, &ctx.cfg)?;
    println!("generated {} files in {}", r.files.len(), ctx.paths.generated.display());
    for f in &r.files {
        let rel = f.strip_prefix(&ctx.paths.generated).unwrap_or(f);
        println!("  {}", rel.display());
    }
    println!("codex developer_instructions: {} of {} bytes", r.codex_bytes, render::CODEX_LIMIT);
    Ok(())
}

pub fn reopen(session: String) -> Result<()> {
    let ctx = Ctx::open()?;
    let sid = ctx.store.resolve_session(&session)?;
    let r = trash::reopen(&ctx.store, &ctx.paths, &sid)?;
    if r.moved > 0 {
        println!("restored {} native file(s)", r.moved);
    }
    for f in &r.kept {
        eprintln!("frag: kept in the trash, its path is taken: {}", plain(&f.display().to_string()));
    }
    if !r.kept.is_empty() {
        eprintln!("frag: move the file at that path away and run `frag reopen {}` again; the trash copy is in {}", short(&sid), trash::session_dir(&ctx.paths, &sid).display());
    }
    println!("{} -> active", short(&sid));
    Ok(())
}

pub fn rm(session: String, native: bool) -> Result<()> {
    use std::io::{IsTerminal, Write};
    let ctx = Ctx::open()?;
    let sid = ctx.store.resolve_session(&session)?;
    if !native {
        ctx.store.set_status(&sid, "trashed")?;
        println!("{} -> trashed (native transcripts untouched)", short(&sid));
        return Ok(());
    }
    let files = trash::native_files(&ctx.store, &sid)?;
    for l in trash::native_warning(&ctx.paths, &ctx.cfg, &sid, &files) {
        println!("{l}");
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("--native needs an interactive terminal; nothing was changed");
    }
    print!("Type yes to move these files to the trash: ");
    std::io::stdout().flush()?;
    let mut ans = String::new();
    std::io::stdin().read_line(&mut ans)?;
    if ans.trim() != "yes" {
        bail!("aborted; nothing was changed");
    }
    let n = trash::trash_native(&ctx.store, &ctx.paths, &sid, &files)?;
    println!("{} -> trashed, {n} native file(s) moved", short(&sid));
    Ok(())
}

pub fn watch() -> Result<()> {
    use notify::{RecursiveMode, Watcher};
    use std::collections::{BTreeSet, HashMap};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    let mut ctx = Ctx::open()?;
    match trash::purge_expired(&ctx.store, &ctx.paths, &ctx.cfg) {
        Ok(n) if n > 0 => println!("purged {n} expired trashed session(s)"),
        Ok(_) => {}
        Err(e) => eprintln!("frag: trash purge failed: {e:#}"),
    }
    ctx.refresh()?;
    if let Err(e) = memory::index::sync(&ctx.store, &ctx.paths, &ctx.cfg) {
        eprintln!("frag: memory sync failed: {e:#}");
    }
    let roots = [
        (AgentKind::Claude, ctx.paths.claude_root().join("projects")),
        (AgentKind::Codex, ctx.paths.codex_root().join("sessions")),
        (AgentKind::Agy, adapters::agy::conversations(&ctx.paths.agy_root())),
    ];
    let mem_dir = ctx.paths.memory_dir();
    let ep_dir = ctx.paths.effective_episodes_dir(&ctx.cfg);
    let (tx, rx) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(tx)?;
    for (_, r) in &roots {
        if r.exists() {
            watcher.watch(r, RecursiveMode::Recursive)?;
            println!("watching {}", r.display());
        } else {
            eprintln!("frag: {} does not exist, not watched", r.display());
        }
    }
    for r in [&mem_dir, &ep_dir] {
        if *r == ep_dir && ep_dir.starts_with(&mem_dir) && mem_dir.exists() {
            continue;
        }
        if r.exists() {
            watcher.watch(r, RecursiveMode::Recursive)?;
            println!("watching {}", r.display());
        }
    }
    let noise_res = crate::noise::compile(&ctx.cfg.noise.extra_patterns);
    let mut pending: BTreeSet<PathBuf> = BTreeSet::new();
    let mut pending_mem = false;
    let mut last_activity: HashMap<String, Instant> = HashMap::new();
    let idle_limit = Duration::from_secs(300);
    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Ok(ev)) => {
                for p in ev.paths {
                    if p.extension().is_some_and(|e| e == "md") && (p.starts_with(&mem_dir) || p.starts_with(&ep_dir)) {
                        pending_mem = true;
                    } else if p.extension().is_some_and(|e| e == "jsonl" || e == "db") {
                        pending.insert(p);
                    } else if let Some(name) = p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".db-wal")) {
                        pending.insert(p.with_file_name(format!("{name}.db")));
                    }
                }
                continue;
            }
            Ok(Err(e)) => eprintln!("frag: watch error: {e}"),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("watcher stopped"),
        }
        for p in std::mem::take(&mut pending) {
            let Some((kind, _)) = roots.iter().find(|(_, r)| p.starts_with(r)) else { continue };
            if !p.exists() {
                continue;
            }
            let ad = adapters::adapter(*kind, &ctx.paths);
            match ingest::ingest_file_with(&ctx.store, ad.as_ref(), &p, &noise_res) {
                Ok(r) if r.changed => {
                    println!("{} ingested {} (+{} items)", chrono::Local::now().format("%H:%M:%S"), p.display(), r.items_inserted);
                    if ctx.cfg.memory.auto_capture
                        && let Ok(Some(seg)) = ctx.store.segment_by_path(&p.to_string_lossy())
                        && let Some(sid) = seg.session_id
                    {
                        last_activity.insert(sid, Instant::now());
                    }
                }
                Ok(_) => {}
                Err(e) => eprintln!("frag: {}: {e:#}", p.display()),
            }
        }
        if pending_mem {
            pending_mem = false;
            match memory::index::sync(&ctx.store, &ctx.paths, &ctx.cfg) {
                Ok(r) if r.indexed > 0 || r.removed > 0 || r.embedded > 0 => {
                    println!(
                        "{} memory sync (indexed {}, removed {}, embedded {})",
                        chrono::Local::now().format("%H:%M:%S"),
                        r.indexed,
                        r.removed,
                        r.embedded
                    );
                }
                Ok(_) => {}
                Err(e) => eprintln!("frag: memory sync failed: {e:#}"),
            }
        }
        if ctx.cfg.memory.auto_capture && !last_activity.is_empty() {
            let now = Instant::now();
            let ready: Vec<String> = last_activity
                .iter()
                .filter(|(_, ts)| now.duration_since(**ts) >= idle_limit)
                .map(|(sid, _)| sid.clone())
                .collect();
            for sid in ready {
                last_activity.remove(&sid);
                match memory::capture::capture_session_zero_llm(&ctx.store, &ctx.paths, &ctx.cfg, &sid) {
                    Ok(Some(ep)) => println!(
                        "{} captured memory episode {} ({})",
                        chrono::Local::now().format("%H:%M:%S"),
                        short(&sid),
                        ep.display()
                    ),
                    Ok(None) => {}
                    Err(e) => eprintln!("frag: memory capture {}: {e:#}", short(&sid)),
                }
            }
        }
    }
}

pub fn memory_search(
    query: Vec<String>,
    scope: String,
    workspace: String,
    topic: Option<String>,
    kind: Option<String>,
    all: bool,
    json: bool,
) -> Result<()> {
    let ctx = Ctx::open()?;
    memory::index::sync(&ctx.store, &ctx.paths, &ctx.cfg)?;
    let effective_scope = if all && scope == "auto" { "all".to_string() } else { scope };
    let opts = QueryOpts {
        query: query.join(" "),
        cwd: std::env::current_dir().ok(),
        scope: effective_scope,
        agent: None,
        kind,
        topic,
        workspace,
        active_workspace: None,
        limit: 20,
        include_stale: all,
        include_archive: all,
        log_access: false,
    };
    let hits = memory::index::query(&ctx.store, &ctx.paths, &ctx.cfg, &opts)?;
    if json {
        let v: Vec<_> = hits
            .iter()
            .map(|h| {
                json!({
                    "id": h.id,
                    "path": h.path,
                    "tier": h.tier.as_str(),
                    "title": h.title,
                    "description": h.description,
                    "kind": h.kind,
                    "scope": h.scope,
                    "agent": h.agent,
                    "workspace": h.workspace,
                    "author": h.author,
                    "confirmations": h.confirmations,
                    "pinned": h.pinned,
                    "status": h.status,
                    "score": h.score,
                    "retention": h.retention,
                    "snippet": h.snippet,
                    "linked_from": h.linked_from,
                    "links": h.links,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    for h in &hits {
        let mut mark = String::new();
        if h.kind.eq_ignore_ascii_case("rule") {
            mark.push_str("  [TEAM RULE]");
        }
        if !h.workspace.eq_ignore_ascii_case("personal") {
            let author = if h.author.trim().is_empty() { "member" } else { h.author.trim() };
            mark.push_str(&format!("  [ws:{} · @{}]", plain(&h.workspace), plain(author)));
        }
        if h.pinned {
            mark.push_str("  [pin]");
        }
        println!(
            "{:<14} {:<8} {:<9} {:<18} {:.2}  {}  ({}){mark}",
            plain(&h.id),
            h.tier.as_str(),
            plain(&h.kind),
            plain(&h.scope),
            h.score,
            plain(&truncate(&h.title, 44)),
            plain(&h.path),
        );
        if !h.snippet.is_empty() {
            println!("  {}", plain(&truncate(&h.snippet, 120)));
        }
    }
    Ok(())
}

pub fn memory_ls(scope: Option<String>, tier: Option<String>, stale: bool, json: bool) -> Result<()> {
    let ctx = Ctx::open()?;
    memory::index::sync(&ctx.store, &ctx.paths, &ctx.cfg)?;
    let tier_filter = tier
        .as_deref()
        .map(|t| MemoryTier::parse(t).with_context(|| format!("unknown tier '{t}' (curated|episode)")))
        .transpose()?;
    let rows = memory::index::list_pages(&ctx.store, &ctx.cfg, scope.as_deref(), tier_filter, stale)?;
    if json {
        let v: Vec<_> = rows
            .iter()
            .map(|h| {
                json!({
                    "id": h.id,
                    "path": h.path,
                    "tier": h.tier.as_str(),
                    "title": h.title,
                    "description": h.description,
                    "kind": h.kind,
                    "scope": h.scope,
                    "agent": h.agent,
                    "pinned": h.pinned,
                    "status": h.status,
                    "retention": h.retention,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    for h in &rows {
        let mut marks = String::new();
        if h.pinned {
            marks.push_str("  [pin]");
        }
        if h.status != "active" {
            marks.push_str(&format!("  [{}]", plain(&h.status)));
        }
        println!(
            "{:<14} {:<8} {:<9} {:<18} ret={:.2}  {}  ({}){marks}",
            plain(&h.id),
            h.tier.as_str(),
            plain(&h.kind),
            plain(&h.scope),
            h.retention,
            plain(&truncate(&h.title, 44)),
            plain(&h.path),
        );
    }
    Ok(())
}

pub fn memory_show(id: String) -> Result<()> {
    let ctx = Ctx::open()?;
    memory::index::sync(&ctx.store, &ctx.paths, &ctx.cfg)?;
    let note = memory::index::read_note(&ctx.store, &ctx.paths, &ctx.cfg, &id, false)?;
    println!("# {} ({})", plain(&note.hit.title), plain(&note.hit.id));
    println!("path: {}", plain(&note.hit.path));
    println!(
        "tier: {}  kind: {}  scope: {}  status: {}  pinned: {}  retention: {:.2}",
        note.hit.tier.as_str(),
        plain(&note.hit.kind),
        plain(&note.hit.scope),
        plain(&note.hit.status),
        note.hit.pinned,
        note.hit.retention,
    );
    if !note.hit.workspace.eq_ignore_ascii_case("personal") || !note.hit.author.trim().is_empty() {
        let author = if note.hit.author.trim().is_empty() { "member" } else { note.hit.author.trim() };
        println!(
            "workspace: {}  author: @{}  confirmations: {}",
            plain(&note.hit.workspace),
            plain(author),
            note.hit.confirmations
        );
    }
    if !note.topics.is_empty() {
        let topics: Vec<_> = note.topics.iter().map(|t| plain(t).into_owned()).collect();
        println!("topics: {}", topics.join(", "));
    }
    if !note.tags.is_empty() {
        let tags: Vec<_> = note.tags.iter().map(|t| plain(t).into_owned()).collect();
        println!("tags: {}", tags.join(", "));
    }
    if !note.projects.is_empty() {
        let projects: Vec<_> = note.projects.iter().map(|p| plain(p).into_owned()).collect();
        println!("projects: {}", projects.join(", "));
    }
    if let Some(ref origin) = note.origin_session {
        println!("origin_session: {}", plain(origin));
    }
    if !note.outgoing.is_empty() {
        let links: Vec<_> = note.outgoing.iter().map(|l| plain(l).into_owned()).collect();
        println!("links: {}", links.join(", "));
    }
    if !note.backlinks.is_empty() {
        let back: Vec<_> = note.backlinks.iter().map(|l| plain(l).into_owned()).collect();
        println!("backlinks: {}", back.join(", "));
    }
    println!("\n{}", plain(&note.body));
    Ok(())
}

pub fn memory_capture(session: Option<String>, all: bool, llm: bool, dry_run: bool, quiet: bool) -> Result<()> {
    let _ = all;
    let mut ctx = Ctx::open()?;
    let cancel = AtomicBool::new(false);
    if let Some(s) = session {
        let sid = ctx.store.resolve_session(&s)?;
        if dry_run {
            if llm {
                let rep = memory::capture::extract_session_llm(&ctx.store, &ctx.paths, &ctx.cfg, &sid, &cancel, true)?;
                if !quiet {
                    println!(
                        "capture (dry-run): session {}, notes created {}, superseded {}, skipped {}",
                        short(&sid),
                        rep.notes_created,
                        rep.notes_superseded,
                        rep.skipped
                    );
                }
                for e in &rep.errors {
                    eprintln!("frag: capture error: {}", plain(e));
                }
            } else {
                let sess = ctx.store.session(&sid)?;
                if !quiet {
                    println!(
                        "capture (dry-run): session {} ({} turns, status={})",
                        short(&sid),
                        sess.turns,
                        sess.status
                    );
                }
            }
            return Ok(());
        }
        let ep = memory::capture::capture_session_zero_llm(&ctx.store, &ctx.paths, &ctx.cfg, &sid)?;
        if !quiet {
            match &ep {
                Some(p) => println!("captured episode {} -> {}", short(&sid), p.display()),
                None => println!("capture: {} up to date or skipped", short(&sid)),
            }
        }
        if llm {
            let rep = memory::capture::extract_session_llm(&ctx.store, &ctx.paths, &ctx.cfg, &sid, &cancel, false)?;
            if !quiet {
                println!(
                    "llm extract {}: created {}, superseded {}, skipped {}",
                    short(&sid),
                    rep.notes_created,
                    rep.notes_superseded,
                    rep.skipped
                );
            }
            for e in &rep.errors {
                eprintln!("frag: capture error: {}", plain(e));
            }
        }
        return Ok(());
    }

    ctx.refresh()?;
    if dry_run {
        memory::index::sync(&ctx.store, &ctx.paths, &ctx.cfg)?;
        let st = memory::index::stats(&ctx.store, &ctx.cfg)?;
        if !quiet {
            println!("capture (dry-run): {} pending uncaptured session(s)", st.uncaptured_sessions);
        }
        return Ok(());
    }

    let rep = memory::capture::capture_all_pending(&ctx.store, &ctx.paths, &ctx.cfg, llm, &cancel)?;
    if !quiet {
        println!(
            "capture: checked {}, episodes {}, notes created {}, superseded {}, skipped {}",
            rep.sessions_checked,
            rep.episodes_written,
            rep.notes_created,
            rep.notes_superseded,
            rep.skipped
        );
    }
    for e in &rep.errors {
        eprintln!("frag: capture error: {}", plain(e));
    }
    Ok(())
}

pub fn memory_consolidate(project: Option<String>, llm: bool, dry_run: bool) -> Result<()> {
    let ctx = Ctx::open()?;
    let cancel = AtomicBool::new(false);
    let rep = memory::capture::consolidate_project(&ctx.store, &ctx.paths, &ctx.cfg, project.as_deref(), llm, dry_run, &cancel)?;
    let mode = if dry_run { " (dry-run)" } else { "" };
    println!(
        "consolidate{mode}: checked {} episode(s), created {}, archived/superseded {}, skipped {}",
        rep.sessions_checked,
        rep.notes_created,
        rep.notes_superseded,
        rep.skipped
    );
    for e in &rep.errors {
        eprintln!("frag: consolidate error: {}", plain(e));
    }
    Ok(())
}

pub fn memory_sweep(apply: bool) -> Result<()> {
    let ctx = Ctx::open()?;
    let rep = memory::capture::sweep(&ctx.store, &ctx.paths, &ctx.cfg, !apply)?;
    if rep.archived.is_empty() && rep.deleted.is_empty() {
        println!("sweep: nothing to archive or delete");
        return Ok(());
    }
    let verb_arch = if rep.dry_run { "would archive" } else { "archived" };
    for (path, ret) in &rep.archived {
        println!("{verb_arch}: {} (retention {ret:.2})", plain(path));
    }
    let verb_del = if rep.dry_run { "would delete" } else { "deleted" };
    for path in &rep.deleted {
        println!("{verb_del}: {}", plain(path));
    }
    if rep.dry_run {
        println!("Run with --apply to execute.");
    }
    Ok(())
}

pub fn memory_reindex() -> Result<()> {
    let ctx = Ctx::open()?;
    let rep = memory::index::reindex(&ctx.store, &ctx.paths, &ctx.cfg)?;
    println!(
        "reindexed: scanned {}, indexed {}, removed {}, embedded {}",
        rep.scanned, rep.indexed, rep.removed, rep.embedded
    );
    Ok(())
}

pub fn memory_stats() -> Result<()> {
    let ctx = Ctx::open()?;
    memory::index::sync(&ctx.store, &ctx.paths, &ctx.cfg)?;
    let st = memory::index::stats(&ctx.store, &ctx.cfg)?;
    println!(
        "curated: {}  episodes: {}  pinned: {}  archived: {}  superseded: {}",
        st.curated, st.episodes, st.pinned, st.archived, st.superseded
    );
    if ctx.cfg.memory.embeddings.to_embed_config().enabled() {
        println!("embedded: {} / {}", st.embedded, st.curated + st.episodes);
    }
    println!("uncaptured sessions: {}", st.uncaptured_sessions);
    if st.broken_links.is_empty() {
        println!("broken wikilinks: 0");
    } else {
        println!("broken wikilinks: {}", st.broken_links.len());
        for (from, target) in st.broken_links.iter().take(10) {
            println!("  {} -> {}", plain(from), plain(target));
        }
    }
    Ok(())
}

pub fn usage(agent: Option<String>, cached: bool, json: bool) -> Result<()> {
    let ctx = Ctx::open()?;
    let filter = match agent {
        Some(s) => Some(AgentKind::parse(&s).with_context(|| format!("unknown agent '{s}'"))?),
        None => None,
    };
    let now = now_ms();
    let snap = if cached {
        let mut s = crate::usage::load_snapshot(&ctx.paths, &ctx.store, &ctx.cfg, now);
        if let Some(a) = filter {
            s.agents.retain(|u| u.agent == a);
        }
        s
    } else {
        crate::usage::refresh_snapshot(&ctx.paths, &ctx.store, &ctx.cfg, filter)
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&snap)?);
        return Ok(());
    }

    for (i, u) in snap.agents.iter().enumerate() {
        if i > 0 {
            println!();
        }
        let mut head = u.agent.name().to_string();
        if let Some(t) = &u.live.tier
            && !t.is_empty()
        {
            head.push_str(&format!(" ({t})"));
        }
        if let Some(a) = &u.live.account {
            head.push_str(&format!(" · {a}"));
        }
        if let Some(c) = u.live.reset_credits {
            head.push_str(&format!(" · {c} reset credits"));
        }
        println!("{head}");
        if u.live.limits.is_empty() {
            if let Some(st) = &u.live.status {
                println!("  limits: {st}");
            } else {
                println!("  limits: none");
            }
        } else {
            for w in &u.live.limits {
                let filled = ((w.percent * 20.0).round() as usize).min(20);
                let bar = format!("{}{}", "█".repeat(filled), "░".repeat(20 - filled));
                let pct = (w.percent * 100.0).round() as u32;
                let reset = crate::usage::format_reset(w.resets_at_ms, now, false);
                let stale = if u.live.stale { " [stale]" } else { "" };
                println!("  {:<15} {bar} {:>3}%  {reset}{stale}", w.label, pct);
            }
            if let Some(st) = &u.live.status {
                println!("  note: {st}");
            }
        }
        println!(
            "  local: today {} tok ({} sess) | 7d {} tok ({} sess) | all {} sess ({} prompts)  {}",
            crate::usage::fmt_tokens(u.local.today_tokens),
            u.local.today_sessions,
            crate::usage::fmt_tokens(u.local.week_tokens),
            u.local.week_sessions,
            u.local.total_sessions,
            u.local.total_prompts,
            crate::usage::sparkline(&u.local.recent_days),
        );
    }
    Ok(())
}

pub fn workspace_ls() -> Result<()> {
    let ctx = Ctx::open()?;
    if ctx.cfg.workspaces.remote.is_empty() {
        println!("no remote workspaces configured (run `frag workspace join <url> --workspace <id> --token <tok>`)");
        return Ok(());
    }
    let tokens = config::load_workspace_tokens(&ctx.paths);
    for ws in &ctx.cfg.workspaces.remote {
        let active = if ctx.cfg.workspaces.active.eq_ignore_ascii_case(&ws.name) {
            "*"
        } else {
            " "
        };
        let tok_state = if tokens.get(&ws.name).is_some_and(|t| !t.trim().is_empty()) {
            "token:ok"
        } else {
            "token:missing"
        };
        let topics = if ws.topics.is_empty() { "-".to_string() } else { ws.topics.join(",") };
        let projects = if ws.projects.is_empty() { "-".to_string() } else { ws.projects.join(",") };
        println!(
            "{active} {:<16} role={:<5} publish={:<6} {tok_state:<13} topics={:<16} projects={:<16} {}",
            plain(&ws.name),
            plain(&ws.role),
            ws.auto_publish.as_str(),
            plain(&topics),
            plain(&projects),
            plain(&ws.url),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn workspace_join(
    url: String,
    workspace: String,
    token: String,
    topics: Vec<String>,
    projects: Vec<String>,
    ca_cert: Option<PathBuf>,
    allow_insecure_http: bool,
) -> Result<()> {
    let ctx = Ctx::open()?;
    let res = workspace::join_workspace(
        &ctx.store,
        &ctx.paths,
        &ctx.cfg,
        JoinOpts {
            url,
            workspace,
            token,
            topics,
            projects,
            ca_cert: ca_cert.map(|p| p.to_string_lossy().into_owned()),
            allow_insecure_http,
        },
    )?;
    println!(
        "joined workspace '{}' at {} (role={}, actor=@{}, auto_publish={}) — synced {} notes, {} shared sessions",
        plain(&res.workspace),
        plain(&res.url),
        plain(&res.role),
        plain(&res.actor),
        res.auto_publish.as_str(),
        res.notes_synced,
        res.sessions_synced,
    );
    Ok(())
}

pub fn workspace_sync(name: Option<String>) -> Result<()> {
    let ctx = Ctx::open()?;
    let reports = workspace::sync_all_workspaces(&ctx.store, &ctx.paths, &ctx.cfg, name.as_deref())?;
    if reports.is_empty() {
        println!("no remote workspaces configured");
        return Ok(());
    }
    for r in reports {
        println!(
            "{:<16} notes_synced={}  sessions_synced={}",
            plain(&r.workspace),
            r.notes_synced,
            r.sessions_synced,
        );
    }
    Ok(())
}

pub fn workspace_rm(name: String) -> Result<()> {
    let ctx = Ctx::open()?;
    workspace::remove_workspace(&ctx.store, &ctx.paths, &ctx.cfg, &name)?;
    println!("removed workspace '{}'", plain(&name));
    Ok(())
}

fn sync_workspace_assets_batch(paths: &Paths, cfg: &Config, name: Option<&str>) -> Result<()> {
    if let Some(ws) = name {
        let updated = workspace::sync_workspace_assets(paths, cfg, ws, None)?;
        let status = if updated { "updated" } else { "up to date" };
        println!("{:<16} assets {status}", plain(ws));
        return Ok(());
    }
    if cfg.workspaces.remote.is_empty() {
        println!("no remote workspaces configured");
        return Ok(());
    }
    let mut failures = Vec::new();
    for ws in &cfg.workspaces.remote {
        match workspace::sync_workspace_assets(paths, cfg, &ws.name, None) {
            Ok(updated) => {
                let status = if updated { "updated" } else { "up to date" };
                println!("{:<16} assets {status}", plain(&ws.name));
            }
            Err(err) => {
                let detail = format!("{err:#}");
                eprintln!("{:<16} assets failed: {}", plain(&ws.name), plain(&detail));
                failures.push(format!("{}: {}", plain(&ws.name), plain(&detail)));
            }
        }
    }
    if !failures.is_empty() {
        bail!("workspace assets sync failed: {}", failures.join("; "));
    }
    Ok(())
}

pub fn workspace_assets_sync(name: Option<String>) -> Result<()> {
    let ctx = Ctx::open()?;
    sync_workspace_assets_batch(&ctx.paths, &ctx.cfg, name.as_deref())
}

fn resolve_configured_ws_name<'a>(ctx: &'a Ctx, ws: &str) -> Result<&'a str> {
    ctx.cfg
        .workspaces
        .remote
        .iter()
        .find(|w| w.name.eq_ignore_ascii_case(ws.trim()))
        .map(|w| w.name.as_str())
        .with_context(|| {
            format!("remote workspace '{ws}' is not configured (run `frag workspace join` first)")
        })
}

pub fn workspace_instructions_get(ws: String) -> Result<()> {
    let ctx = Ctx::open()?;
    let ws_name = resolve_configured_ws_name(&ctx, &ws)?;
    let _ = workspace::sync_workspace_assets(&ctx.paths, &ctx.cfg, ws_name, Some(5));
    let path = workspace::workspace_instructions_path(&ctx.paths, ws_name);
    let content = std::fs::read_to_string(&path).unwrap_or_default();
    if content.trim().is_empty() {
        println!("no instructions configured for workspace '{}'", plain(ws_name));
    } else {
        print!("{}", plain(&content));
        if !content.ends_with('\n') {
            println!();
        }
    }
    Ok(())
}

pub fn workspace_instructions_set(ws: String, file: PathBuf) -> Result<()> {
    let ctx = Ctx::open()?;
    let ws_name = resolve_configured_ws_name(&ctx, &ws)?.to_string();
    let content = std::fs::read_to_string(&file)
        .with_context(|| format!("reading instructions file {}", file.display()))?;
    let saved = workspace::set_workspace_instructions(&ctx.paths, &ctx.cfg, &ws_name, &content)?;
    println!(
        "updated instructions for workspace '{}' (v{}, {} bytes)",
        plain(&ws_name),
        saved.version,
        saved.content.len()
    );
    Ok(())
}

pub fn workspace_skill_ls(ws: String) -> Result<()> {
    let ctx = Ctx::open()?;
    let ws_name = resolve_configured_ws_name(&ctx, &ws)?;
    let _ = workspace::sync_workspace_assets(&ctx.paths, &ctx.cfg, ws_name, Some(5));
    let meta = workspace::load_workspace_assets_meta(&ctx.paths, ws_name);
    if !meta.skills.is_empty() {
        for sk in &meta.skills {
            if sk.description.trim().is_empty() {
                println!(
                    "{:<24} v{:<3} {:>2} file(s)",
                    plain(&sk.name),
                    sk.version,
                    sk.file_count
                );
            } else {
                println!(
                    "{:<24} v{:<3} {:>2} file(s)  {}",
                    plain(&sk.name),
                    sk.version,
                    sk.file_count,
                    plain(&truncate(&sk.description, 60))
                );
            }
        }
        return Ok(());
    }
    let dir = workspace::workspace_skills_dir(&ctx.paths, ws_name);
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("SKILL.md").is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    if names.is_empty() {
        println!("no skills in workspace '{}'", plain(ws_name));
    } else {
        for n in names {
            println!("{}", plain(&n));
        }
    }
    Ok(())
}

pub fn workspace_skill_push(ws: String, dir: PathBuf) -> Result<()> {
    let ctx = Ctx::open()?;
    let ws_name = resolve_configured_ws_name(&ctx, &ws)?.to_string();
    let saved = workspace::push_workspace_skill(&ctx.paths, &ctx.cfg, &ws_name, &dir)?;
    println!(
        "pushed skill '{}' to workspace '{}' (v{}, {} file(s))",
        plain(&saved.name),
        plain(&ws_name),
        saved.version,
        saved.files.len()
    );
    Ok(())
}

pub fn workspace_skill_rm(ws: String, name: String) -> Result<()> {
    let ctx = Ctx::open()?;
    let ws_name = resolve_configured_ws_name(&ctx, &ws)?.to_string();
    workspace::delete_workspace_skill(&ctx.paths, &ctx.cfg, &ws_name, &name)?;
    println!(
        "removed skill '{}' from workspace '{}'",
        plain(&name),
        plain(&ws_name)
    );
    Ok(())
}

pub fn memory_publish(
    note: String,
    ws_name: String,
    topics: Vec<String>,
    redact: bool,
    dry_run: bool,
) -> Result<()> {
    let ctx = Ctx::open()?;
    let input = resolve_publish_note_input(&ctx, &note, topics, redact)?;
    let out = workspace::publish_note(&ctx.store, &ctx.paths, &ctx.cfg, &ws_name, input, dry_run)?;
    if out.dry_run {
        println!("[dry-run] workspace={} title=\"{}\"", plain(&ws_name), plain(&out.sanitized_title));
        println!("redacted={} stripped={}", out.redacted_count, out.stripped_count);
        println!("---\n{}", plain(&out.sanitized_body));
        return Ok(());
    }
    let rec = out.note.context("server did not return published note")?;
    let author = if rec.author.trim().is_empty() { "member" } else { rec.author.trim() };
    println!(
        "published {} to workspace '{}' (status={}, author=@{}, topics={}, redacted={}, stripped={})",
        plain(&rec.id),
        plain(&ws_name),
        plain(&rec.status),
        plain(author),
        if rec.topics.is_empty() { "-".to_string() } else { rec.topics.join(",") },
        out.redacted_count,
        out.stripped_count,
    );
    Ok(())
}

fn resolve_publish_note_input(
    ctx: &Ctx,
    note: &str,
    cli_topics: Vec<String>,
    redact: bool,
) -> Result<PublishNoteInput> {
    let clean_cli_topics: Vec<String> = cli_topics
        .into_iter()
        .map(|t| memory::slugify(&t))
        .filter(|t| !t.is_empty())
        .collect();

    let path = std::path::Path::new(note);
    if path.is_file() {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading note file {}", path.display()))?;
        let parsed = memory::frontmatter::parse(&raw);
        let fallback_title = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Untitled note")
            .to_string();
        let first_h1 = parsed.body.lines().find_map(|line| {
            line.trim()
                .strip_prefix("# ")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
        let title = parsed
            .meta
            .name
            .filter(|s| !s.trim().is_empty())
            .or(first_h1)
            .unwrap_or(fallback_title);
        let mut topics = parsed.meta.topics;
        for t in clean_cli_topics {
            if !topics.iter().any(|x| x.eq_ignore_ascii_case(&t)) {
                topics.push(t);
            }
        }
        let mut projects = parsed.meta.projects;
        if let Some(ref sc) = parsed.meta.scope
            && let Some(p) = sc.strip_prefix("project:")
            && !projects.iter().any(|x| x.eq_ignore_ascii_case(p))
        {
            projects.push(p.to_string());
        }
        return Ok(PublishNoteInput {
            title,
            description: parsed.meta.description.unwrap_or_default(),
            body: parsed.body,
            kind: parsed.meta.kind.unwrap_or_else(|| "fact".to_string()),
            topics,
            tags: parsed.meta.tags,
            projects,
            supersedes: parsed.meta.supersedes,
            redact,
        });
    }

    memory::index::sync(&ctx.store, &ctx.paths, &ctx.cfg)?;
    let detail = memory::index::read_note(&ctx.store, &ctx.paths, &ctx.cfg, note, false)?;
    let mut topics = detail.topics;
    for t in clean_cli_topics {
        if !topics.iter().any(|x| x.eq_ignore_ascii_case(&t)) {
            topics.push(t);
        }
    }
    let mut projects = detail.projects;
    if let Some(p) = detail.hit.scope.strip_prefix("project:")
        && !projects.iter().any(|x| x.eq_ignore_ascii_case(p))
    {
        projects.push(p.to_string());
    }
    Ok(PublishNoteInput {
        title: detail.hit.title,
        description: detail.hit.description,
        body: detail.body,
        kind: detail.hit.kind,
        topics,
        tags: detail.tags,
        projects,
        supersedes: Vec::new(),
        redact,
    })
}

pub fn memory_topics(ws_opt: Option<String>) -> Result<()> {
    let ctx = Ctx::open()?;
    let tokens = config::load_workspace_tokens(&ctx.paths);
    let target_ws = ws_opt.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let list = if let Some(name) = target_ws {
        if name.eq_ignore_ascii_case("personal") {
            workspace::local_topics_summary(&ctx.store, Some("personal"))?
        } else if let Some(ws) = ctx
            .cfg
            .workspaces
            .remote
            .iter()
            .find(|w| w.name.eq_ignore_ascii_case(name))
            && let Some(tok) = tokens.get(&ws.name)
        {
            match workspace::list_workspace_topics(ws, tok) {
                Ok(remote) => remote,
                Err(_) => workspace::local_topics_summary(&ctx.store, Some(&ws.name))?,
            }
        } else {
            workspace::local_topics_summary(&ctx.store, Some(name))?
        }
    } else if let Some(ws) = ctx.cfg.workspaces.remote.first()
        && let Some(tok) = tokens.get(&ws.name)
    {
        match workspace::list_workspace_topics(ws, tok) {
            Ok(remote) => remote,
            Err(_) => workspace::local_topics_summary(&ctx.store, None)?,
        }
    } else {
        workspace::local_topics_summary(&ctx.store, None)?
    };

    if list.is_empty() {
        println!("no topics found");
        return Ok(());
    }
    for t in list {
        println!(
            "{:<20} notes={}  verified={}  sessions={}",
            plain(&t.slug),
            t.note_count,
            t.verified_count,
            t.session_count,
        );
    }
    Ok(())
}

pub fn memory_topic(slug: String, ws_opt: Option<String>) -> Result<()> {
    let ctx = Ctx::open()?;
    let tokens = config::load_workspace_tokens(&ctx.paths);
    let target_ws = ws_opt.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let remote_cfg = target_ws
        .and_then(|name| {
            if name.eq_ignore_ascii_case("personal") {
                None
            } else {
                ctx.cfg
                    .workspaces
                    .remote
                    .iter()
                    .find(|w| w.name.eq_ignore_ascii_case(name))
            }
        })
        .or_else(|| {
            if target_ws.is_some() {
                None
            } else {
                ctx.cfg.workspaces.remote.first()
            }
        });

    let brief = if let Some(ws) = remote_cfg
        && let Some(tok) = tokens.get(&ws.name)
    {
        match workspace::fetch_topic_brief(&ctx.store, ws, tok, &slug) {
            Ok(b) => b,
            Err(err) => {
                let cached = workspace::local_topic_brief(&ctx.store, Some(&ws.name), &slug)?;
                if cached.is_empty() {
                    return Err(err);
                }
                cached
            }
        }
    } else {
        workspace::local_topic_brief(&ctx.store, target_ws, &slug)?
    };

    if brief.is_empty() {
        println!("no notes found for topic '{}'", plain(&slug));
        return Ok(());
    }
    println!("# Topic: {}", plain(&brief.topic));
    for (heading, notes) in [
        ("Rules / Invariants", &brief.rules),
        ("Decisions", &brief.decisions),
        ("Gotchas", &brief.gotchas),
        ("Procedures", &brief.procedures),
        ("Facts", &brief.facts),
    ] {
        if notes.is_empty() {
            continue;
        }
        println!("\n## {heading}");
        for n in notes {
            let author = if n.author.trim().is_empty() { "member" } else { n.author.trim() };
            let ver = if n.verified_at.is_some() { " [verified]" } else { "" };
            println!(
                "  [{}] @{}{ver} (c={}) — {}",
                plain(&n.id),
                plain(author),
                n.confirmations,
                plain(&n.title)
            );
            if !n.description.trim().is_empty() {
                println!("    {}", plain(&n.description));
            }
        }
    }
    Ok(())
}

pub fn session_share(
    sid: String,
    ws_name: String,
    mode: String,
    topics: Vec<String>,
    include_tools: bool,
    redact: bool,
    dry_run: bool,
) -> Result<()> {
    let mut ctx = Ctx::open()?;
    ctx.refresh()?;
    let resolved = ctx.store.resolve_session(&sid)?;
    let out = workspace::share_session(
        &ctx.store,
        &ctx.paths,
        &ctx.cfg,
        ShareSessionOpts {
            session: resolved,
            workspace: ws_name.clone(),
            mode,
            topics,
            include_tools,
            redact,
            dry_run,
        },
    )?;
    if out.dry_run {
        println!(
            "[dry-run] workspace={} turns={} redacted={} stripped={}",
            plain(&ws_name),
            out.turn_count,
            out.redacted_count,
            out.stripped_count
        );
        return Ok(());
    }
    let rec = out.record.context("missing created shared session record")?;
    println!(
        "shared session {} -> workspace '{}' as {} (mode={}, v{}, turns={}, redacted={}, stripped={})",
        short(&sid),
        plain(&ws_name),
        plain(&rec.id),
        plain(&rec.access_mode),
        rec.version,
        out.turn_count,
        out.redacted_count,
        out.stripped_count,
    );
    Ok(())
}

pub fn session_ls(ws_name: String, topic: Option<String>) -> Result<()> {
    let ctx = Ctx::open()?;
    let rows = workspace::list_remote_sessions(
        &ctx.store,
        &ctx.paths,
        &ctx.cfg,
        &ws_name,
        topic.as_deref(),
    )?;
    if rows.is_empty() {
        println!("no shared sessions in workspace '{}'", plain(&ws_name));
        return Ok(());
    }
    for r in rows {
        let lock = r
            .locked_by
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|u| format!("locked:@{u}"))
            .unwrap_or_else(|| "unlocked".to_string());
        println!(
            "{:<16} {:<3} v{:<3} {:>3}t  {:<18} @{:<12} {}",
            plain(&r.id),
            plain(&r.access_mode),
            r.version,
            r.turn_count,
            plain(&lock),
            plain(if r.shared_by.is_empty() { "member" } else { &r.shared_by }),
            plain(&truncate(&r.title, 48)),
        );
    }
    Ok(())
}

fn reserve_workspace_snapshot(ctx: &Ctx, ws: &str, snap_id: &str) -> Result<launch::ActiveSessionLock> {
    let lock = launch::ActiveSessionLock::try_acquire_workspace(&ctx.paths, ws, snap_id)?;
    launch::check_workspace_links(&ctx.store, &ctx.paths, ws, snap_id, None)?;
    Ok(lock)
}

pub fn session_pull(snap_id: String, ws_name: String) -> Result<()> {
    let ctx = Ctx::open()?;
    let _reservation = reserve_workspace_snapshot(&ctx, &ws_name, &snap_id)?;
    let res = workspace::pull_session(&ctx.store, &ctx.paths, &ctx.cfg, &ws_name, &snap_id)?;
    println!(
        "pulled {} (v{}, mode={}) from workspace '{}' -> local session {} (use `frag resume {}`)",
        plain(&res.record.id),
        res.record.version,
        plain(&res.record.access_mode),
        plain(&ws_name),
        short(&res.local_session_id),
        short(&res.local_session_id),
    );
    Ok(())
}

pub fn session_lock(snap_id: String, ws_name: String, ttl_secs: u64) -> Result<()> {
    let ctx = Ctx::open()?;
    let _reservation = reserve_workspace_snapshot(&ctx, &ws_name, &snap_id)?;
    let grant = workspace::lock_session(&ctx.store, &ctx.paths, &ctx.cfg, &ws_name, &snap_id, ttl_secs)?;
    println!(
        "locked {} in workspace '{}' by @{} (v{}, expires {})",
        plain(&snap_id),
        plain(&ws_name),
        plain(&grant.locked_by),
        grant.version,
        plain(&grant.lock_expires_at),
    );
    Ok(())
}

pub fn session_unlock(snap_id: String, ws_name: String, force: bool) -> Result<()> {
    let ctx = Ctx::open()?;
    let _reservation = if force { None } else { Some(reserve_workspace_snapshot(&ctx, &ws_name, &snap_id)?) };
    workspace::unlock_session(&ctx.store, &ctx.paths, &ctx.cfg, &ws_name, &snap_id, force)?;
    println!("unlocked {} in workspace '{}'", plain(&snap_id), plain(&ws_name));
    Ok(())
}

pub fn session_push(snap_id: String, ws_name: String, session_id: Option<String>, redact: bool) -> Result<()> {
    let mut ctx = Ctx::open()?;
    ctx.refresh()?;
    let (effective_snap, resolved) = match session_id {
        Some(local_arg) => (snap_id, ctx.store.resolve_session(&local_arg)?),
        None => {
            if let Ok(local_sid) = ctx.store.resolve_session(&snap_id)
                && let Ok(sess) = ctx.store.session(&local_sid)
                && sess.workspace.eq_ignore_ascii_case(&ws_name)
            {
                let target_snap = sess.remote_snap_id.clone().unwrap_or_else(|| local_sid.clone());
                (target_snap, local_sid)
            } else if let Some(linked) = ctx.store.session_by_remote_snap(&ws_name, &snap_id)? {
                (snap_id, linked.id)
            } else {
                bail!(
                    "cannot resolve local session for '{}' in workspace '{}'; pass --session <local_sid>",
                    plain(&snap_id),
                    plain(&ws_name),
                );
            }
        }
    };
    let _local = launch::ActiveSessionLock::try_acquire(&ctx.paths, &resolved)?;
    let _snapshot = launch::ActiveSessionLock::try_acquire_workspace(&ctx.paths, &ws_name, &effective_snap)?;
    launch::check_workspace_links(&ctx.store, &ctx.paths, &ws_name, &effective_snap, Some(&resolved))?;
    let updated = workspace::push_session(
        &ctx.store,
        &ctx.paths,
        &ctx.cfg,
        &ws_name,
        &effective_snap,
        &resolved,
        redact,
    )?;
    println!(
        "pushed local session {} -> {} in workspace '{}' (v{}, {} turns)",
        short(&resolved),
        plain(&updated.id),
        plain(&ws_name),
        updated.version,
        updated.turns.len(),
    );
    Ok(())
}

pub fn server_init(dir: Option<PathBuf>, external_pg: bool) -> Result<()> {
    let target = dir.unwrap_or_else(|| PathBuf::from("frag-server"));
    let report = workspace::server_init(&target, external_pg)?;
    let db_mode = if report.external_pg { "external-pg" } else { "embedded-pg" };
    println!("initialized frag-server ({db_mode}) in {}", report.dir.display());
    println!("  compose: {}", report.compose_file.display());
    println!("  env:     {} (0600)", report.env_file.display());
    println!("  guide:   {}", report.readme_file.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_escapes_terminal_controls() {
        assert_eq!(plain("a\tb\nc"), "a\tb\nc");
        assert_eq!(plain("x\u{1b}]52;c;aGk=\u{7}y\r"), "x\\u{1b}]52;c;aGk=\\u{7}y\\u{d}");
        assert_eq!(plain("\u{9b}31m"), "\\u{9b}31m");
    }

    #[test]
    fn turn_ranges() {
        assert_eq!(parse_turns("5").unwrap(), (5, 5));
        assert_eq!(parse_turns("10-20").unwrap(), (10, 20));
        assert_eq!(parse_turns("3-").unwrap(), (3, i64::MAX));
        assert!(parse_turns("x").is_err());
    }

    #[test]
    fn relative() {
        let now = 10_000_000_000;
        assert_eq!(relative_time(Some(now - 30_000), now), "now");
        assert_eq!(relative_time(Some(now - 5 * 60_000), now), "5m ago");
        assert_eq!(relative_time(Some(now - 3 * 3_600_000), now), "3h ago");
        assert_eq!(relative_time(Some(now - 2 * 86_400_000), now), "2d ago");
    }

    #[test]
    fn new_spec_validates_model_and_effort_before_creating_session() {
        let d = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            paths: Paths::with_home(d.path()),
            cfg: Config::default(),
            store: Store::open_in_memory().unwrap(),
        };
        assert!(new_spec(&ctx, AgentKind::Claude, Some("--bad".into()), None, d.path().into(), None, None).is_err());
        assert!(new_spec(&ctx, AgentKind::Claude, None, Some("bad;effort".into()), d.path().into(), None, None).is_err());
        let n: i64 = ctx.store.conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "no placeholder session should be created on invalid model/effort");
    }

    #[test]
    fn new_spec_in_resolves_workspace_and_default_share_mode() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        for (name, role) in [("team-rw", "rw"), ("team-admin", "admin"), ("team-ro", "ro")] {
            cfg.workspaces.remote.push(config::RemoteWorkspaceCfg {
                name: name.into(),
                url: "https://team.example.com".into(),
                topics: vec![],
                projects: vec![],
                auto_sync_mins: 5,
                role: role.into(),
                auto_publish: config::AutoPublishMode::Live,
                ca_cert: None,
                allow_insecure_http: false,
            });
        }
        let ctx = Ctx {
            paths: Paths::with_home(d.path()),
            cfg,
            store: Store::open_in_memory().unwrap(),
        };

        let (s_pers, _) = new_spec_in(&ctx, AgentKind::Claude, None, None, d.path().into(), None, None, "personal", None).unwrap();
        let row = ctx.store.session(&s_pers).unwrap();
        assert_eq!((row.workspace.as_str(), row.share_mode.as_str()), ("personal", "private"));

        let (s_rw, _) = new_spec_in(&ctx, AgentKind::Claude, None, None, d.path().into(), None, None, "team-rw", None).unwrap();
        let row = ctx.store.session(&s_rw).unwrap();
        assert_eq!((row.workspace.as_str(), row.share_mode.as_str()), ("team-rw", "rw"));

        let (s_adm, _) = new_spec_in(&ctx, AgentKind::Claude, None, None, d.path().into(), None, None, "team-admin", None).unwrap();
        let row = ctx.store.session(&s_adm).unwrap();
        assert_eq!((row.workspace.as_str(), row.share_mode.as_str()), ("team-admin", "rw"));

        let (s_ro, _) = new_spec_in(&ctx, AgentKind::Claude, None, None, d.path().into(), None, None, "team-ro", None).unwrap();
        let row = ctx.store.session(&s_ro).unwrap();
        assert_eq!((row.workspace.as_str(), row.share_mode.as_str()), ("team-ro", "private"));

        let (s_explicit_ro, _) = new_spec_in(&ctx, AgentKind::Claude, None, None, d.path().into(), None, None, "team-rw", Some("ro")).unwrap();
        let row = ctx.store.session(&s_explicit_ro).unwrap();
        assert_eq!((row.workspace.as_str(), row.share_mode.as_str()), ("team-rw", "ro"));

        // Invalid combinations must fail cleanly without creating a session.
        assert!(new_spec_in(&ctx, AgentKind::Claude, None, None, d.path().into(), None, None, "team-ro", Some("rw")).is_err());
        assert!(new_spec_in(&ctx, AgentKind::Claude, None, None, d.path().into(), None, None, "unknown-ws", None).is_err());
        assert!(new_spec_in(&ctx, AgentKind::Claude, None, None, d.path().into(), None, None, "personal", Some("rw")).is_err());

        // ls --workspace normalization handles case-insensitive personal, all, and configured canonical names.
        assert_eq!(normalize_ls_workspace(&ctx.cfg, None), None);
        assert_eq!(normalize_ls_workspace(&ctx.cfg, Some("ALL")), None);
        assert_eq!(normalize_ls_workspace(&ctx.cfg, Some("Personal")).as_deref(), Some("personal"));
        assert_eq!(normalize_ls_workspace(&ctx.cfg, Some("TEAM-RW")).as_deref(), Some("team-rw"));
    }

    #[test]
    fn workspace_assets_sync_batch_continues_past_offline_workspace() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        paths.ensure().unwrap();

        let dead_port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let online_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let online_port = online_listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = online_listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = serde_json::json!({
                    "instructions": {
                        "workspace_id": "online-ws",
                        "content": "Online synced rule.",
                        "version": 1
                    },
                    "skills": [],
                    "etag": "\"v1\""
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let mut cfg = Config::default();
        cfg.workspaces.remote.push(config::RemoteWorkspaceCfg {
            name: "offline-ws".into(),
            url: format!("http://127.0.0.1:{dead_port}"),
            role: "rw".into(),
            allow_insecure_http: true,
            ..Default::default()
        });
        cfg.workspaces.remote.push(config::RemoteWorkspaceCfg {
            name: "online-ws".into(),
            url: format!("http://127.0.0.1:{online_port}"),
            role: "rw".into(),
            allow_insecure_http: true,
            ..Default::default()
        });
        config::save_workspace_token(&paths, "offline-ws", "frag_ws_off").unwrap();
        config::save_workspace_token(&paths, "online-ws", "frag_ws_on").unwrap();

        let err = sync_workspace_assets_batch(&paths, &cfg, None).unwrap_err();
        srv.join().unwrap();
        assert!(format!("{err:#}").contains("offline-ws"), "{err:#}");
        let synced = std::fs::read_to_string(workspace::workspace_instructions_path(&paths, "online-ws")).unwrap();
        assert!(synced.contains("Online synced rule."), "{synced}");
    }
}
