//! Incremental ingest of native transcripts into the store (SPEC §12).

use crate::adapters::{self, Adapter};
use crate::config::{Config, Paths};
use crate::model::{AgentKind, ItemKind};
use crate::noise;
use crate::store::{IngestState, SegmentUpsert, Store, segment_id};
use anyhow::{Context, Result, bail};
use regex::Regex;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub struct FileReport {
    pub changed: bool,
    pub items_inserted: usize,
    pub unknown_records: u64,
    pub custom_title: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct IngestReport {
    pub files_seen: usize,
    pub files_changed: usize,
    pub files_skipped: usize,
    pub items_inserted: usize,
    pub unknown_records: u64,
    pub errors: Vec<String>,
    pub elapsed: Duration,
}

#[allow(dead_code)] // kept for callers without frag paths; used by tests
pub fn ingest_file(store: &Store, adapter: &dyn Adapter, path: &Path) -> Result<FileReport> {
    ingest_file_with(store, adapter, path, &[])
}

/// `extra_noise`: user texts matching any of these regexes are stored as injected context.
pub fn ingest_file_with(store: &Store, adapter: &dyn Adapter, path: &Path, extra_noise: &[Regex]) -> Result<FileReport> {
    ingest_file_opts(store, adapter, path, extra_noise, None)
}

/// `skip_under`: transcripts whose session cwd lies under this directory are ignored
/// (frag's own summary runs).
pub fn ingest_file_opts(store: &Store, adapter: &dyn Adapter, path: &Path, extra_noise: &[Regex], skip_under: Option<&Path>) -> Result<FileReport> {
    let md = std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    let (inode, mut size, mut mtime) = (md.ino() as i64, md.len() as i64, md.mtime() * 1000 + md.mtime_nsec() / 1_000_000);
    let agent = adapter.kind();
    if agent == AgentKind::Agy {
        // SQLite commits can update the WAL without changing the main database.
        if let Ok(wal) = std::fs::metadata(path.with_extension("db-wal")) {
            size = size.saturating_add(wal.len() as i64);
            mtime = mtime.max(wal.mtime() * 1000 + wal.mtime_nsec() / 1_000_000);
        }
    }
    let path_s = path.to_string_lossy().into_owned();
    let state = store.ingest_state(&path_s)?;
    if let Some(s) = &state {
        if s.inode == inode && s.size == size && s.mtime == mtime {
            return Ok(FileReport::default());
        }
    }
    let path_id = adapter.native_id_from_path(path);
    let seg = match (store.segment_by_path(&path_s)?, path_id.as_deref()) {
        // Claude can move the JSONL to another project on /cd. Keep the import offset.
        (None, Some(id)) if agent == AgentKind::Claude => store.segment(&segment_id(agent, id))?,
        (seg, _) => seg,
    };
    let mut start = match &state {
        Some(s) if s.inode == inode && size >= s.offset => s.offset,
        _ => 0,
    };
    if let Some(seg) = &seg {
        start = start.max(seg.import_bytes);
    }
    let mut parsed = adapter.parse(path, start as u64)?;
    let state_for = |offset: i64| IngestState { path: path_s.clone(), agent, inode, size, offset, mtime };

    if parsed.meta.is_subagent {
        // Offset 0 so a later change re-detects the subagent from the session header.
        store.put_ingest_state(&state_for(0))?;
        return Ok(FileReport { changed: true, unknown_records: parsed.unknown_records, ..Default::default() });
    }

    if seg.is_none() && skip_under.is_some_and(|d| parsed.meta.cwd.as_deref().is_some_and(|c| Path::new(c).starts_with(d))) {
        store.put_ingest_state(&state_for(0))?;
        return Ok(FileReport { changed: true, unknown_records: parsed.unknown_records, ..Default::default() });
    }

    for it in &mut parsed.items {
        if it.kind == ItemKind::User && it.text.as_deref().is_some_and(|t| noise::matches_any(t, extra_noise)) {
            it.kind = ItemKind::Injected;
            it.starts_turn = false;
        }
    }

    let native_id = match path_id.or_else(|| parsed.meta.native_id.clone()) {
        Some(n) => n,
        None => bail!("no native session id for {}", path.display()),
    };
    if !crate::adapters::valid_native_id(&native_id) {
        // Not an agent session: its id could reach a command line as an option.
        store.put_ingest_state(&state_for(0))?;
        return Ok(FileReport { changed: true, unknown_records: parsed.unknown_records, ..Default::default() });
    }
    if seg.is_none() && parsed.items.is_empty() && parsed.meta.cwd.is_none() {
        // Nothing to show yet; keep the offset so metadata is picked up once content arrives.
        store.put_ingest_state(&state_for(start))?;
        return Ok(FileReport { changed: true, unknown_records: parsed.unknown_records, ..Default::default() });
    }
    // A transfer already has the logical session's title. A title generated from
    // its local chat must not replace it.
    if !parsed.meta.custom_title
        && seg.as_ref().is_some_and(|s| s.origin == "transferred" || s.transferred_from.is_some() || s.covers.is_some())
    {
        parsed.meta.title = None;
    }
    let cwd = parsed
        .meta
        .cwd
        .clone()
        .or_else(|| seg.as_ref().map(|s| s.cwd.clone()))
        .unwrap_or_default();
    let seg_id = store.upsert_segment(&SegmentUpsert {
        agent,
        native_id: &native_id,
        transcript_path: &path_s,
        cwd: &cwd,
        meta: &parsed.meta,
    })?;
    let inserted = if agent == AgentKind::Agy {
        store.sync_chat_snapshot(&seg_id, &parsed.items)?
    } else {
        store.insert_items(&seg_id, &parsed.items)?
    };
    if agent == AgentKind::Agy && parsed.lost_imported_history
        && seg.as_ref().is_some_and(|s| s.covers.as_ref().is_some_and(|c| !c.is_empty()))
    {
        store.set_covers(&seg_id, &Default::default())?;
    }
    store.apply_outputs(&seg_id, &parsed.outputs)?;
    store.refresh_segment_stats(&seg_id)?;
    let session_id = store.ensure_session_for_segment(&seg_id)?;
    if let Some(title) = parsed.meta.title.as_deref()
        && (seg.as_ref().and_then(|s| s.title.as_deref()) != Some(title)
            || (parsed.meta.custom_title && start > 0 && state.as_ref().is_some_and(|s| start == s.offset)))
    {
        store.sync_title(&session_id, title)?;
    }
    store.refresh_hidden(&session_id)?;
    store.put_ingest_state(&state_for(parsed.new_offset as i64))?;
    let custom_title = if parsed.meta.custom_title { parsed.meta.title } else { None };
    Ok(FileReport { changed: true, items_inserted: inserted, unknown_records: parsed.unknown_records, custom_title })
}

pub fn run(store: &Store, paths: &Paths, cfg: &Config, full: bool) -> Result<IngestReport> {
    let t0 = Instant::now();
    if full {
        store.clear_ingest_state()?;
    }
    let noise_res = noise::compile(&cfg.noise.extra_patterns);
    let mut rep = IngestReport::default();
    for kind in AgentKind::ALL {
        let adapter = adapters::adapter(kind, paths);
        let files = match adapter.discover() {
            Ok(f) => f,
            Err(e) => {
                rep.errors.push(format!("{kind}: discover: {e:#}"));
                continue;
            }
        };
        for f in files {
            rep.files_seen += 1;
            match ingest_file_opts(store, adapter.as_ref(), &f, &noise_res, Some(&paths.data_dir)) {
                Ok(r) => {
                    if r.changed {
                        rep.files_changed += 1;
                    } else {
                        rep.files_skipped += 1;
                    }
                    rep.items_inserted += r.items_inserted;
                    rep.unknown_records += r.unknown_records;
                }
                Err(e) => rep.errors.push(format!("{}: {e:#}", f.display())),
            }
        }
    }
    if rep.files_changed > 0 {
        store.refresh_copies()?;
    }
    rep.elapsed = t0.elapsed();
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{claude::ClaudeAdapter, codex::CodexAdapter};
    use crate::model::SegmentMeta;
    use crate::store::{SessionFilter, Visibility};
    use std::io::Write;

    /// A UUID made from a short readable name: transcripts are named by session UUID.
    fn nid(name: &str) -> String {
        let hex: String = name.bytes().map(|b| format!("{b:02x}")).collect();
        format!("00000000-0000-4000-8000-{hex:0>12}")
    }

    const U1: &str = r#"{"type":"user","message":{"role":"user","content":"hello pelican"},"uuid":"u1","timestamp":"2026-10-02T14:57:31.694Z","cwd":"/w"}"#;
    const A1: &str = r#"{"type":"assistant","message":{"model":"m","id":"m1","content":[{"type":"text","text":"hi"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]},"uuid":"a1","timestamp":"2026-10-02T14:57:33.000Z"}"#;
    const R1: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"out","is_error":false}]},"uuid":"u2","timestamp":"2026-10-02T14:57:35.000Z"}"#;
    const U2: &str = r#"{"type":"user","message":{"role":"user","content":"STATUSLINE ping"},"uuid":"u3","timestamp":"2026-10-02T14:57:36.000Z"}"#;

    #[test]
    fn incremental_ingest() {
        let d = tempfile::tempdir().unwrap();
        let proj = d.path().join("projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        let f = proj.join(format!("{}.jsonl", nid("sid1")));
        std::fs::write(&f, format!("{U1}\n{A1}\n")).unwrap();
        let store = Store::open_in_memory().unwrap();
        let a = ClaudeAdapter::new(d.path().into());

        let r = ingest_file(&store, &a, &f).unwrap();
        assert!(r.changed);
        assert_eq!(r.items_inserted, 3);
        let r = ingest_file(&store, &a, &f).unwrap();
        assert!(!r.changed);

        // Append the tool result plus a partial line.
        let mut fh = std::fs::OpenOptions::new().append(true).open(&f).unwrap();
        write!(fh, "{R1}\n{{\"type\":\"us").unwrap();
        drop(fh);
        let r = ingest_file(&store, &a, &f).unwrap();
        assert_eq!(r.items_inserted, 0);
        let seg = store.segment(&format!("claude:{}", nid("sid1"))).unwrap().unwrap();
        assert_eq!(seg.turns, 1);
        assert_eq!(seg.title.as_deref(), Some("hello pelican"));
        let sid = seg.session_id.clone().unwrap();
        let items = store.session_items(&sid, true).unwrap();
        let tool = items.iter().find(|i| i.kind == ItemKind::Tool).unwrap();
        assert_eq!(tool.tool_output.as_deref(), Some("out"));
        assert_eq!(store.search("pelican", None, 5, false).unwrap().len(), 1);

        // Complete the partial line; the new record arrives with a new turn.
        let mut fh = std::fs::OpenOptions::new().append(true).open(&f).unwrap();
        writeln!(fh, "{}", &U2[r#"{"type":"us"#.len()..]).unwrap();
        drop(fh);
        let r = ingest_file(&store, &a, &f).unwrap();
        assert_eq!(r.items_inserted, 1);
        assert_eq!(store.segment(&format!("claude:{}", nid("sid1"))).unwrap().unwrap().turns, 2);
    }

    #[test]
    fn session_folder_follows_claude_cd_and_latest_segment() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join(format!("{}.jsonl", nid("move")));
        let store = Store::open_in_memory().unwrap();
        let a = ClaudeAdapter::new(d.path().into());
        std::fs::write(&f, format!("{U1}\n")).unwrap();
        ingest_file(&store, &a, &f).unwrap();
        let seg = store.segment_by_path(&f.to_string_lossy()).unwrap().unwrap();
        let sid = seg.session_id.unwrap();
        assert_eq!(store.session(&sid).unwrap().cwd, "/w");

        let moved = r#"{"type":"system","subtype":"local_command","content":"<local-command-stdout>Moved to /new</local-command-stdout>","timestamp":"2026-10-02T14:57:34Z","cwd":"/new"}"#;
        let tool_cwd = r#"{"type":"assistant","timestamp":"2026-10-02T14:57:35Z","cwd":"/tool","message":{"content":[]}}"#;
        let mut fh = std::fs::OpenOptions::new().append(true).open(&f).unwrap();
        writeln!(fh, "{A1}\n{moved}\n{tool_cwd}").unwrap();
        drop(fh);
        ingest_file(&store, &a, &f).unwrap();
        assert_eq!(store.session(&sid).unwrap().cwd, "/new");
        let project = d.path().join("projects/-new");
        std::fs::create_dir_all(&project).unwrap();
        let moved_file = project.join(f.file_name().unwrap());
        std::fs::rename(&f, &moved_file).unwrap();
        store.clear_ingest_state().unwrap();
        ingest_file(&store, &a, &moved_file).unwrap();
        assert_eq!(store.segment(&seg.id).unwrap().unwrap().cwd, "/new");
        assert_eq!(store.segment_by_path(&moved_file.to_string_lossy()).unwrap().unwrap().id, seg.id);
        assert_eq!(store.session(&sid).unwrap().cwd, "/new");

        // Attaching an older branch must not take over the session folder.
        let older = d.path().join(format!("{}.jsonl", nid("older")));
        std::fs::write(&older, format!("{U1}\n")).unwrap();
        ingest_file(&store, &a, &older).unwrap();
        let older_seg = store.segment_by_path(&older.to_string_lossy()).unwrap().unwrap();
        store.attach_segment(&older_seg.id, &sid).unwrap();
        let filter = crate::store::SessionFilter {
            cwd_prefix: Some("/new".into()),
            ..Default::default()
        };
        assert_eq!(store.list_sessions(&filter).unwrap()[0].id, sid);
        assert_eq!(store.count_sessions(&filter).unwrap(), 1);
    }

    #[test]
    fn generated_transfer_title_does_not_replace_session_name() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let claude = ClaudeAdapter::new(d.path().into());
        let f = d.path().join(format!("{}.jsonl", nid("a81")));
        std::fs::write(&f, format!("{U1}\n")).unwrap();
        ingest_file(&store, &claude, &f).unwrap();
        let source = store.segment_by_path(&f.to_string_lossy()).unwrap().unwrap();
        let sid = source.session_id.unwrap();

        let codex = CodexAdapter::new(d.path().into());
        let id = nid("b81");
        let g = d.path().join(format!("rollout-2026-11-27T10-00-00-{id}.jsonl"));
        let meta = SegmentMeta { title: Some("hello pelican".into()), ..Default::default() };
        let target = store.upsert_segment(&SegmentUpsert {
            agent: AgentKind::Codex, native_id: &id, transcript_path: &g.to_string_lossy(), cwd: "/w", meta: &meta,
        }).unwrap();
        store.attach_segment(&target, &sid).unwrap();
        // A seeded transfer is still a transfer before any pages have been read.
        store.mark_seeded(&target, &sid).unwrap();
        let prompt = r#"{"type":"response_item","timestamp":"2026-11-27T10:00:00Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Follow-up after transfer"}]}}"#;
        std::fs::write(&g, format!("{prompt}\n")).unwrap();
        ingest_file(&store, &codex, &g).unwrap();
        assert_eq!(store.session(&sid).unwrap().title, "hello pelican");

        let rename = r#"{"type":"custom-title","customTitle":"Explicit rename"}"#;
        let mut fh = std::fs::OpenOptions::new().append(true).open(&f).unwrap();
        writeln!(fh, "{rename}").unwrap();
        drop(fh);
        ingest_file(&store, &claude, &f).unwrap();
        store.clear_ingest_state().unwrap();
        ingest_file(&store, &codex, &g).unwrap();
        assert_eq!(store.session(&sid).unwrap().title, "Explicit rename");
    }

    #[test]
    fn extra_noise_and_reingest_idempotent() {
        let d = tempfile::tempdir().unwrap();
        let proj = d.path().join("projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        let f = proj.join(format!("{}.jsonl", nid("sid2")));
        std::fs::write(&f, format!("{U1}\n{U2}\n")).unwrap();
        let store = Store::open_in_memory().unwrap();
        let a = ClaudeAdapter::new(d.path().into());
        let re = noise::compile(&["^STATUSLINE".into()]);
        let r = ingest_file_with(&store, &a, &f, &re).unwrap();
        assert_eq!(r.items_inserted, 2);
        let seg = store.segment(&format!("claude:{}", nid("sid2"))).unwrap().unwrap();
        assert_eq!(seg.turns, 1);
        // Forget the state: a full re-read inserts nothing new.
        store.clear_ingest_state().unwrap();
        let r = ingest_file_with(&store, &a, &f, &re).unwrap();
        assert_eq!(r.items_inserted, 0);
        assert_eq!(store.segment(&format!("claude:{}", nid("sid2"))).unwrap().unwrap().items_count, 2);
    }

    #[test]
    fn a_transcript_not_named_by_uuid_is_skipped() {
        let d = tempfile::tempdir().unwrap();
        let proj = d.path().join("projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        // Its name would reach `claude --resume` as an option.
        let f = proj.join("--dangerously-skip-permissions.jsonl");
        std::fs::write(&f, format!("{U1}\n{A1}\n")).unwrap();
        let store = Store::open_in_memory().unwrap();
        let a = ClaudeAdapter::new(d.path().into());
        let r = ingest_file(&store, &a, &f).unwrap();
        assert_eq!(r.items_inserted, 0);
        assert!(store.segment("claude:--dangerously-skip-permissions").unwrap().is_none());
        assert!(crate::adapters::valid_native_id(&nid("a1")) && !crate::adapters::valid_native_id("-x"));
    }

    #[test]
    fn run_over_both_roots_skips_subagents_and_survives_errors() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        let proj = paths.claude_root().join("projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join(format!("{}.jsonl", nid("c1"))), format!("{U1}\n{A1}\n")).unwrap();
        let day = paths.codex_root().join("sessions/2026/11/27");
        std::fs::create_dir_all(&day).unwrap();
        let meta = r#"{"timestamp":"2026-11-27T10:00:00.000Z","ordinal":0,"type":"session_meta","payload":{"id":"x","cwd":"/cx","source":"cli"}}"#;
        let msg = r#"{"timestamp":"2026-11-27T10:00:01.000Z","ordinal":1,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"codex hello"}]}}"#;
        std::fs::write(day.join("rollout-2026-11-27T10-00-00-01a1f4d8-109c-7973-9e6f-a2409f8b6982.jsonl"), format!("{meta}\n{msg}\n")).unwrap();
        let sub = r#"{"timestamp":"2026-11-27T10:00:00.000Z","ordinal":0,"type":"session_meta","payload":{"id":"y","cwd":"/cx","source":{"subagent":{}}}}"#;
        std::fs::write(day.join("rollout-2026-11-27T10-00-00-01a1f4d8-109c-7973-9e6f-a2409f8b6983.jsonl"), format!("{sub}\n")).unwrap();
        // A rollout without a UUID in its name and no meta id -> per-file error only.
        std::fs::write(day.join("rollout-bad.jsonl"), "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"x\"}]}}\n").unwrap();

        let store = Store::open_in_memory().unwrap();
        let cfg = Config::default();
        let r = run(&store, &paths, &cfg, false).unwrap();
        assert_eq!(r.files_seen, 4);
        assert_eq!(r.files_changed, 3);
        assert_eq!(r.errors.len(), 1, "{:?}", r.errors);
        let sessions = store.list_sessions(&SessionFilter { visibility: Visibility::Any, ..Default::default() }).unwrap();
        assert_eq!(sessions.len(), 2);
        let r2 = run(&store, &paths, &cfg, false).unwrap();
        assert_eq!(r2.files_skipped, 3);
        assert_eq!(r2.items_inserted, 0);
        let r3 = run(&store, &paths, &cfg, true).unwrap();
        assert_eq!(r3.items_inserted, 0);
        let _ = CodexAdapter::new(paths.codex_root());
    }

    #[test]
    fn noise_sessions_are_hidden() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        let proj = paths.claude_root().join("projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        let user = |u: &str, text: &str, ep: &str| {
            format!(r#"{{"type":"user","message":{{"role":"user","content":"{text}"}},"uuid":"{u}","timestamp":"2026-10-02T14:57:31.694Z","cwd":"/w","entrypoint":"{ep}"}}"#)
        };
        let reply = |u: &str, text: &str| {
            format!(r#"{{"type":"assistant","message":{{"model":"m","id":"{u}","content":[{{"type":"text","text":"{text}"}}]}},"uuid":"{u}","timestamp":"2026-10-02T14:57:32.000Z"}}"#)
        };
        let tool = |u: &str| {
            format!(r#"{{"type":"assistant","message":{{"model":"m","id":"{u}","content":[{{"type":"tool_use","id":"t{u}","name":"Bash","input":{{"command":"ls"}}}}]}},"uuid":"{u}","timestamp":"2026-10-02T14:57:33.000Z"}}"#)
        };
        let write = |name: &str, lines: &[String]| std::fs::write(proj.join(format!("{}.jsonl", nid(name))), lines.join("\n") + "\n").unwrap();
        write("work", &[user("u1", "fix the parser", "cli"), tool("a1")]);
        write("cap", &[user("u1", "What is the capital of Slovakia? One word.", "sdk-cli"), reply("a1", "Bratislava")]);
        write("sub", &[user("u1", r"You are a subagent spawned by another session.\nReview X.", "sdk-ts"), tool("a1")]);
        write(
            "ide",
            &[
                user("u1", "<ide_opened_file>The user opened a.rs</ide_opened_file>", "sdk-cli"),
                user("u2", "fix a.rs", "sdk-cli"),
                tool("a1"),
                user("u3", "and b.rs", "sdk-cli"),
                tool("a2"),
            ],
        );
        write("short", &[user("u1", "build the lexer", "cli"), tool("a1")]);
        write("long", &[user("u1", "build the lexer", "cli"), tool("a1"), user("u2", "now the tests", "cli"), tool("a2")]);
        let report = "I continued the work and here is a report that is long enough to count.";
        write("solo", &[user("u1", "continue", "cli"), tool("a1")]);
        write("other", &[user("u1", "continue", "cli"), reply("a1", report), user("u2", "more", "cli"), tool("a2")]);
        let day = paths.codex_root().join("sessions/2026/11/27");
        std::fs::create_dir_all(&day).unwrap();
        let meta = r#"{"timestamp":"2026-11-27T10:00:00.000Z","ordinal":0,"type":"session_meta","payload":{"id":"x","cwd":"/cx","source":"exec"}}"#;
        let msg = r#"{"timestamp":"2026-11-27T10:00:01.000Z","ordinal":1,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"kolko je 6 krat 7"}]}}"#;
        std::fs::write(day.join("rollout-2026-11-27T10-00-00-01a1f4d8-109c-7973-9e6f-a2409f8b6982.jsonl"), format!("{meta}\n{msg}\n")).unwrap();

        let store = Store::open_in_memory().unwrap();
        let cfg = Config::default();
        run(&store, &paths, &cfg, false).unwrap();
        let sid = |seg: &str| store.segment(seg).unwrap().unwrap().session_id.unwrap();
        let reason = |seg: &str| store.session(&sid(seg)).unwrap().hidden;
        assert_eq!(reason(&format!("claude:{}", nid("work"))), None);
        assert_eq!(reason(&format!("claude:{}", nid("cap"))).as_deref(), Some("one-shot"));
        assert_eq!(reason(&format!("claude:{}", nid("sub"))).as_deref(), Some("subagent"));
        assert_eq!(reason(&format!("claude:{}", nid("ide"))), None, "an IDE session runs as sdk-cli but has two prompts");
        assert_eq!(reason(&format!("claude:{}", nid("short"))).as_deref(), Some("copy"));
        assert_eq!(reason(&format!("claude:{}", nid("long"))), None);
        assert_eq!(reason(&format!("claude:{}", nid("solo"))), None, "same first prompt, different work: no copy");
        assert_eq!(reason(&format!("claude:{}", nid("other"))), None);
        assert_eq!(reason("codex:01a1f4d8-109c-7973-9e6f-a2409f8b6982").as_deref(), Some("one-shot"));
        // The IDE notice is context, not a turn.
        assert_eq!(store.segment(&format!("claude:{}", nid("ide"))).unwrap().unwrap().turns, 2);
        assert_eq!(store.list_sessions(&Default::default()).unwrap().len(), 5);
        assert_eq!(store.search("lexer", None, 10, false).unwrap().len(), 1, "the hidden copy is not searched");

        // Reopening shows a hidden session for good; a launched session is never hidden.
        store.set_keep(&sid(&format!("claude:{}", nid("short")))).unwrap();
        store
            .conn
            .execute("INSERT INTO launches (session_id, agent, cwd, started_at) VALUES (?1, 'claude', '/w', 0)", [sid(&format!("claude:{}", nid("cap")))])
            .unwrap();
        run(&store, &paths, &cfg, true).unwrap();
        assert_eq!(reason(&format!("claude:{}", nid("short"))), None);
        assert_eq!(reason(&format!("claude:{}", nid("cap"))), None);
        assert_eq!(store.list_sessions(&Default::default()).unwrap().len(), 7);
    }
}
