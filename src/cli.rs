//! Non-interactive commands: index, ls, search, show, archive, reopen, attach.

use crate::config::{Config, Paths};
use crate::ingest;
use crate::model::{AgentKind, ItemKind, est_tokens, now_ms};
use crate::store::{SessionFilter, SessionRow, Store};
use anyhow::{Context, Result, bail};
use serde_json::json;

pub struct Ctx {
    pub paths: Paths,
    pub cfg: Config,
    pub store: Store,
}

impl Ctx {
    pub fn open() -> Result<Self> {
        let paths = Paths::from_env()?;
        paths.ensure()?;
        let cfg = Config::load(&paths)?;
        let store = Store::open(&paths.db)?;
        Ok(Ctx { paths, cfg, store })
    }

    /// Incremental ingest; cheap when nothing changed. Per-file errors go to stderr.
    pub fn refresh(&self) -> Result<()> {
        let rep = ingest::run(&self.store, &self.paths, &self.cfg, false)?;
        for e in rep.errors.iter().take(3) {
            eprintln!("frag: index warning: {e}");
        }
        Ok(())
    }
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

fn home_rel(paths: &Paths, cwd: &str) -> String {
    let home = paths.home.to_string_lossy();
    match cwd.strip_prefix(home.as_ref()) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => cwd.to_string(),
    }
}

fn truncate(s: &str, max: usize) -> String {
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

fn chain_str(chain: &[AgentKind]) -> String {
    chain.iter().map(|a| a.short().to_string()).collect::<Vec<_>>().join("→")
}

fn size_tokens(cfg: &Config, s: &SessionRow) -> i64 {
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
    let ctx = Ctx::open()?;
    ctx.refresh()?;
    let agent = match agent {
        Some(a) => Some(AgentKind::parse(&a).with_context(|| format!("unknown agent '{a}' (claude|codex)"))?),
        None => None,
    };
    let cwd_prefix = cwd.map(|c| match c.strip_prefix('~') {
        Some(rest) => format!("{}{}", ctx.paths.home.display(), rest),
        None => c,
    });
    let statuses = if all { vec!["active".to_string(), "archived".to_string()] } else { vec![] };
    let rows = ctx.store.list_sessions(&SessionFilter { agent, cwd_prefix, statuses, limit: None })?;
    let now = now_ms();
    if json {
        let v: Vec<_> = rows
            .iter()
            .map(|s| {
                json!({
                    "id": s.id, "title": s.title, "cwd": s.cwd, "status": s.status, "origin": s.origin,
                    "chain": s.chain.iter().map(|a| a.as_str()).collect::<Vec<_>>(),
                    "turns": s.turns, "approx_tokens": size_tokens(&ctx.cfg, s),
                    "last_activity_at": s.last_activity_at,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    for s in &rows {
        println!(
            "{:<8}  {:<5} {:<40}  {:<32} {:>4}t {:>9}  {}",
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

pub fn search(query: Vec<String>, session: Option<String>, json: bool) -> Result<()> {
    let ctx = Ctx::open()?;
    ctx.refresh()?;
    let sid = session.map(|s| ctx.store.resolve_session(&s)).transpose()?;
    let hits = ctx.store.search(&query.join(" "), sid.as_deref(), 50)?;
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
    let ctx = Ctx::open()?;
    ctx.refresh()?;
    let sid = ctx.store.resolve_session(&session)?;
    let s = ctx.store.session(&sid)?;
    let (lo, hi) = match &turns {
        Some(t) => parse_turns(t)?,
        None => (0, i64::MAX),
    };
    println!("# {} {} [{}] {}", short(&s.id), s.title, chain_str(&s.chain), home_rel(&ctx.paths, &s.cwd));
    for it in ctx.store.session_items(&sid, tools)? {
        if it.turn < lo || it.turn > hi {
            continue;
        }
        let text = it.text.as_deref().unwrap_or("");
        match it.kind {
            ItemKind::User => println!("t{} user: {}", it.turn, text),
            ItemKind::Assistant => println!("t{} {}: {}", it.turn, it.agent.as_str(), text),
            ItemKind::CompactSummary if tools => println!("[t{} compact summary, {} chars]", it.turn, text.chars().count()),
            ItemKind::Tool if tools => {
                println!("[t{} {}]", it.turn, it.marker.as_deref().unwrap_or(it.tool_name.as_deref().unwrap_or("tool")));
                if let Some(out) = it.tool_output.as_deref().filter(|o| !o.is_empty()) {
                    let cut: String = out.chars().take(2000).collect();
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
