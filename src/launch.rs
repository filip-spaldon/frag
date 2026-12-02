//! Launching an agent for a frag session (SPEC §8, §9, §12). Used by the CLI and later the TUI.

use crate::adapters::{self, Adapter, Injection, LaunchRequest};
use crate::cli::Ctx;
use crate::ingest;
use crate::model::{AgentKind, now_ms};
use crate::noise;
use crate::render;
use crate::store;
use anyhow::{Context, Result, bail};
use rusqlite::params;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

/// Title of a frag-origin session until its first segment provides one.
pub const PLACEHOLDER_TITLE: &str = "new session";

#[derive(Clone, Debug)]
pub struct LaunchSpec {
    pub session_id: String,
    pub agent: AgentKind,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Native session id to resume; `None` starts a new native session.
    pub resume_native: Option<String>,
    pub prompt: Option<String>,
    /// Non-interactive: capture stdout (`claude -p` / `codex exec`).
    pub print: bool,
    /// A seeded transfer: what its pages hold (the last item of each segment), recorded on the
    /// new segment.
    pub covers: Option<std::collections::HashMap<String, i64>>,
    pub agy_seed: Option<crate::transfer_run::AgySeed>,
}

#[derive(Debug, Default)]
pub struct LaunchOutcome {
    pub native_id: Option<String>,
    pub segment_id: Option<String>,
    /// Captured stdout in print mode.
    pub stdout: Option<String>,
    pub success: bool,
    /// Nothing was said, so the agent wrote no transcript and frag kept no session.
    pub discarded: bool,
}

pub fn build_injection(ctx: &Ctx, agent: AgentKind, cwd: &Path) -> Result<Injection> {
    if !ctx.cfg.agent_enabled(agent) {
        bail!("{} is not set up in frag (frag setup)", agent.name());
    }
    // Every launch: settings, skills and subagents of frag's agent home follow the shared layer
    // (render_if_stale syncs the homes when it renders).
    if !render::render_if_stale(&ctx.paths, &ctx.cfg)? {
        crate::env::sync(&ctx.paths, &ctx.cfg)?;
    }
    let g = &ctx.paths.generated;
    let mut inj = Injection {
        mcp: crate::settings::launch_mcp(&ctx.paths, agent, cwd)?,
        memory_dir: None,
        frag_bin: Some(std::env::current_exe().context("locating the frag executable")?),
        ..Default::default()
    };
    // Claude: instructions per launch; memory, skills and subagents come from its home. Codex
    // reads everything from its home (AGENTS.md, config.toml, skills).
    if agent == AgentKind::Claude {
        inj.instructions_file = Some(g.join("claude/instructions.md"));
    }
    Ok(inj)
}

fn claimed_ids(ctx: &Ctx) -> Result<Vec<String>> {
    let mut st = ctx.store.conn.prepare("SELECT native_id FROM launches WHERE native_id IS NOT NULL")?;
    Ok(st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

/// Finds the native transcript of this launch.
fn find_native(ctx: &Ctx, ad: &dyn Adapter, spec: &LaunchSpec, new_id: &Option<String>, since_ms: i64, agy_log: Option<&Path>) -> Result<Option<(String, PathBuf)>> {
    if let Some(id) = spec.resume_native.as_ref().or(new_id.as_ref()) {
        let seg = ctx.store.segment(&store::segment_id(spec.agent, id))?;
        let path = seg.map(|s| PathBuf::from(s.transcript_path)).or_else(|| ad.transcript_path(&spec.cwd, id));
        return Ok(path.filter(|p| p.exists()).map(|p| (id.clone(), p)));
    }
    if let Some(log) = agy_log {
        return adapters::agy::created_conversation(log, &ctx.paths.agy_root());
    }
    ad.identify_new(&spec.cwd, since_ms, &claimed_ids(ctx)?)
}

fn ingest_and_attach(ctx: &Ctx, ad: &dyn Adapter, spec: &LaunchSpec, native: &(String, PathBuf)) -> Result<String> {
    let noise_res = noise::compile(&ctx.cfg.noise.extra_patterns);
    let ingested = ingest::ingest_file_with(&ctx.store, ad, &native.1, &noise_res)?;
    let seg_id = store::segment_id(spec.agent, &native.0);
    let seg = ctx.store.segment(&seg_id)?.context("segment missing after ingest")?;
    if spec.agent == AgentKind::Agy && seg.cwd.is_empty() && !spec.cwd.as_os_str().is_empty() {
        ctx.store.conn.execute("UPDATE segments SET cwd=?2 WHERE id=?1", params![seg_id, spec.cwd.to_string_lossy()])?;
    }
    if seg.session_id.as_deref() != Some(spec.session_id.as_str()) {
        ctx.store.attach_segment(&seg_id, &spec.session_id)?;
    }
    if spec.covers.is_some() && spec.resume_native.is_none() {
        ctx.store.mark_seeded(&seg_id, &spec.session_id)?;
    }
    if let Some(c) = &spec.covers
        && spec.agy_seed.as_ref().is_none_or(|seed| seed.complete())
        && seg.covers.is_none()
    {
        ctx.store.set_covers(&seg_id, c)?;
    }
    if spec.resume_native.is_none() && let Some(title) = ingested.custom_title {
        ctx.store.sync_title(&spec.session_id, &title)?;
    } else if spec.resume_native.is_none() && spec.covers.is_none()
        && let Some(title) = seg.title.as_deref()
    {
        ctx.store.sync_title(&spec.session_id, title)?;
    }
    ctx.store.touch_session(&spec.session_id)?;
    Ok(seg_id)
}

pub fn launch(ctx: &Ctx, spec: &LaunchSpec) -> Result<LaunchOutcome> {
    if let Some(id) = spec.resume_native.as_deref().filter(|id| !adapters::valid_native_id(id)) {
        bail!("not a session id: {id:?}");
    }
    if let Some(m) = spec.model.as_deref().filter(|m| !m.is_empty() && !adapters::valid_model(m)) {
        bail!("invalid model name: {m:?}");
    }
    if let Some(e) = spec.effort.as_deref().filter(|e| !e.is_empty() && !adapters::valid_effort(e)) {
        bail!("invalid effort level: {e:?}");
    }
    let ad = adapters::adapter(spec.agent, &ctx.paths);
    let mut injection = build_injection(ctx, spec.agent, &spec.cwd)?;
    let _mcp_guard = if spec.agent == AgentKind::Claude {
        if let Some(json) = adapters::claude::mcp_config_json(&injection, &spec.session_id) {
            let dir = ctx.paths.generated.join("claude");
            std::fs::create_dir_all(&dir)?;
            let path = dir.join(format!("mcp-{}.json", uuid::Uuid::new_v4()));
            let mut f = adapters::create_private(&path)?;
            std::io::Write::write_all(&mut f, json.as_bytes())?;
            injection.mcp_config_file = Some(path.clone());
            Some(PrivateLog(path))
        } else {
            None
        }
    } else {
        None
    };
    let new_id = (spec.agent == AgentKind::Claude && spec.resume_native.is_none()).then(|| uuid::Uuid::new_v4().to_string());
    let req = LaunchRequest {
        cwd: spec.cwd.clone(),
        model: spec.model.clone(),
        effort: spec.effort.clone(),
        resume: spec.resume_native.clone(),
        new_native_id: new_id.clone(),
        frag_session: spec.session_id.clone(),
        injection,
        initial_prompt: spec.prompt.clone(),
        print: spec.print,
    };
    let mut cmd = ad.launch_command(&req, ctx.cfg.agent(spec.agent))?;
    let agy_log = if spec.agent == AgentKind::Agy && spec.resume_native.is_none() {
        let path = ctx.paths.agy_root().join(format!("antigravity-cli/log/frag-{}.log", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(path.parent().unwrap())?;
        adapters::create_private(&path)?;
        cmd.arg("--log-file").arg(&path);
        Some(PrivateLog(path))
    } else {
        None
    };
    let log_path = agy_log.as_ref().map(|log| log.0.as_path());
    if let Some(seed) = &spec.agy_seed {
        cmd.env("FRAG_AGY_SEED", seed.id.to_string());
    }
    let started = now_ms();
    ctx.store.conn.execute(
        "INSERT INTO launches (session_id, agent, cwd, started_at, native_id) VALUES (?1,?2,?3,?4,?5)",
        params![spec.session_id, spec.agent.as_str(), spec.cwd.to_string_lossy(), started, spec.resume_native.clone().or(new_id.clone())],
    )?;
    let launch_row = ctx.store.conn.last_insert_rowid();

    let mut out = LaunchOutcome::default();
    if spec.print {
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        let o = cmd.output().with_context(|| format!("running {}", ctx.cfg.agent(spec.agent).binary))?;
        out.success = o.status.success();
        out.stdout = Some(String::from_utf8_lossy(&o.stdout).into_owned());
    } else {
        let mut child = cmd.spawn().with_context(|| format!("running {}", ctx.cfg.agent(spec.agent).binary))?;
        let mut last_poll = Instant::now();
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            std::thread::sleep(Duration::from_millis(250));
            if last_poll.elapsed() >= Duration::from_secs(5) {
                last_poll = Instant::now();
                // Keep the index live; errors here are not fatal.
                if let Ok(Some(n)) = find_native(ctx, ad.as_ref(), spec, &new_id, started, log_path) {
                    let _ = ingest_and_attach(ctx, ad.as_ref(), spec, &n);
                }
            }
        };
        out.success = status.success();
    }

    // The agent may flush its transcript just after exit.
    let mut native = find_native(ctx, ad.as_ref(), spec, &new_id, started, log_path)?;
    if native.is_none() {
        for _ in 0..6 {
            std::thread::sleep(Duration::from_millis(500));
            native = find_native(ctx, ad.as_ref(), spec, &new_id, started, log_path)?;
            if native.is_some() {
                break;
            }
        }
    }
    if let Some(n) = native {
        out.segment_id = Some(ingest_and_attach(ctx, ad.as_ref(), spec, &n)?);
        ctx.store
            .conn
            .execute("UPDATE launches SET native_id=?2 WHERE id=?1", params![launch_row, n.0])?;
        out.native_id = Some(n.0);
    }
    Ok(out)
}


struct PrivateLog(PathBuf);

impl Drop for PrivateLog {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
