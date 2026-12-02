//! Non-interactive commands: index, ls, search, show, archive, reopen, attach.

use crate::config::{Config, Paths};
use crate::adapters;
use crate::ingest;
use crate::launch::{self, LaunchSpec, PLACEHOLDER_TITLE};
use crate::render;
use crate::trash;
use crate::model::{AgentKind, ItemKind, est_tokens, now_ms};
use crate::store::{SegmentRow, SessionFilter, SessionRow, Store, Visibility};
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::path::PathBuf;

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

pub fn ls(agent: Option<String>, cwd: Option<String>, all: bool, json: bool) -> Result<()> {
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
    let (statuses, visibility) = if all {
        (vec!["active".to_string(), "archived".to_string()], Visibility::Any)
    } else {
        (vec![], Visibility::Shown)
    };
    let rows = ctx.store.list_sessions(&SessionFilter { agent, cwd_prefix, statuses, visibility, limit: None })?;
    let now = now_ms();
    if json {
        let v: Vec<_> = rows
            .iter()
            .map(|s| {
                json!({
                    "id": s.id, "title": s.title, "cwd": s.cwd, "status": s.status, "origin": s.origin,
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

/// Creates the frag session and the launch spec of a brand-new native session.
pub fn new_spec(
    ctx: &Ctx,
    kind: AgentKind,
    model: Option<String>,
    effort: Option<String>,
    cwd: PathBuf,
    title: Option<&str>,
    print: Option<String>,
) -> Result<(String, LaunchSpec)> {
    let acfg = ctx.cfg.agent(kind);
    let model = model.unwrap_or_else(|| acfg.default_model.clone());
    let effort = effort.unwrap_or_else(|| acfg.default_effort.clone());
    adapters::validate_model_effort(Some(&model), Some(&effort))?;
    let sid = ctx.store.create_session(title.unwrap_or(PLACEHOLDER_TITLE), &cwd.to_string_lossy(), "frag")?;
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

pub fn new(
    agent: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    cwd: Option<PathBuf>,
    title: Option<String>,
    print: Option<String>,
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
    let (sid, spec) = new_spec(&ctx, kind, model, effort, cwd, title.as_deref(), print)?;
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
    let out = finish_quiet(ctx, sid, launch::launch(ctx, &resume_spec(sid, seg, model, effort, print)))?;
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
    use std::collections::BTreeSet;
    use std::sync::mpsc;
    use std::time::Duration;
    let mut ctx = Ctx::open()?;
    match trash::purge_expired(&ctx.store, &ctx.paths, &ctx.cfg) {
        Ok(n) if n > 0 => println!("purged {n} expired trashed session(s)"),
        Ok(_) => {}
        Err(e) => eprintln!("frag: trash purge failed: {e:#}"),
    }
    ctx.refresh()?;
    let roots = [
        (AgentKind::Claude, ctx.paths.claude_root().join("projects")),
        (AgentKind::Codex, ctx.paths.codex_root().join("sessions")),
        (AgentKind::Agy, adapters::agy::conversations(&ctx.paths.agy_root())),
    ];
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
    let noise_res = crate::noise::compile(&ctx.cfg.noise.extra_patterns);
    let mut pending: BTreeSet<PathBuf> = BTreeSet::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Ok(ev)) => {
                for p in ev.paths {
                    if p.extension().is_some_and(|e| e == "jsonl" || e == "db") {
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
                Ok(r) if r.changed => println!("{} ingested {} (+{} items)", chrono::Local::now().format("%H:%M:%S"), p.display(), r.items_inserted),
                Ok(_) => {}
                Err(e) => eprintln!("frag: {}: {e:#}", p.display()),
            }
        }
    }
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
}
