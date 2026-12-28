//! Incremental ingest of native transcripts into the store (SPEC §12).

use crate::adapters::{self, Adapter};
use crate::config::{Config, Paths};
use crate::model::{AgentKind, ItemKind, ParseOutput, ParsedItem, now_ms};
use crate::private_start;
use crate::{curation, noise, sync, workspace};
use crate::store::{IngestState, SegmentRow, SegmentUpsert, Store, segment_id};
use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub struct FileReport {
    pub changed: bool,
    /// Its agent writes it now, or frag cannot read what is in it.
    pub unread: bool,
    pub items_inserted: usize,
    pub unknown_records: u64,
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

#[cfg(test)]
pub fn ingest_file(store: &Store, adapter: &dyn Adapter, path: &Path) -> Result<FileReport> {
    ingest_file_with(store, adapter, path, &[])
}

/// `extra_noise`: user texts matching any of these regexes are stored as injected context. Only for
/// tests: what frag reads goes through `run`, which also binds a new session to its workspace.
#[cfg(test)]
pub fn ingest_file_with(store: &Store, adapter: &dyn Adapter, path: &Path, extra_noise: &[Regex]) -> Result<FileReport> {
    ingest_file_opts(store, adapter, path, extra_noise, None, store.index_since()?, None)
}

struct FileStamp {
    inode: i64,
    size: i64,
    mtime: i64,
    revision: i64,
}

fn file_stamp(agent: AgentKind, path: &Path) -> Result<FileStamp> {
    let md = std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    let mtime_ns = |m: &std::fs::Metadata| m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec());
    let mut revision = mtime_ns(&md);
    let mut size = md.len() as i64;
    if agent == AgentKind::Agy {
        // SQLite commits can update the WAL without changing the main database. An empty one tells
        // nothing: a mere reader makes it too.
        if let Some(wal) = std::fs::metadata(path.with_extension("db-wal")).ok().filter(|wal| wal.len() > 0) {
            revision = revision.max(mtime_ns(&wal));
            size = size.saturating_add(wal.len() as i64);
        }
    }
    // The name the user gives a session of Copilot stands in a file beside its transcript.
    if agent == AgentKind::Copilot && let Ok(about) = std::fs::metadata(path.with_file_name("workspace.yaml")) { revision = revision.max(mtime_ns(&about)); }
    Ok(FileStamp { inode: md.ino() as i64, size, mtime: revision.div_euclid(1_000_000), revision })
}

/// `skip_under`: transcripts whose session cwd lies under this directory are ignored
/// (frag's own summary runs). `team`: the settings that bind a new session to a workspace.
fn ingest_file_opts(store: &Store, adapter: &dyn Adapter, path: &Path, extra_noise: &[Regex], skip_under: Option<&Path>, index_since: i64, team: Option<(&Config, &Paths)>) -> Result<FileReport> {
    let agent = adapter.kind();
    let FileStamp { inode, size, mtime, revision } = file_stamp(agent, path)?;
    let path_s = path.to_string_lossy().into_owned();
    let state = store.ingest_state(&path_s)?;
    if let Some(s) = &state
        && s.inode == inode && s.size == size && s.mtime == mtime
    {
        return Ok(FileReport::default());
    }
    let path_id = adapter.native_id_from_path(path);
    let seg = match (store.segment_by_path(&path_s)?, path_id.as_deref()) {
        // Native transcripts can move. Keep the segment and its imported prefix.
        (None, Some(id)) => store.segment(&segment_id(agent, id))?,
        (seg, _) => seg,
    };
    if mtime < index_since && seg.as_ref().is_none_or(|s| s.session_id.is_none()) {
        return Ok(FileReport::default());
    }
    // Deleted with its session: only an import, which knows no start date, brings it back.
    let purged = |id: &str| Ok::<_, anyhow::Error>(seg.is_none() && index_since != i64::MIN && store.was_purged(&segment_id(agent, id))?);
    if let Some(id) = path_id.as_deref() && purged(id)? {
        return Ok(FileReport::default());
    }
    if let Some(id) = path_id.as_deref() && store.is_crew_native(agent, id)? {
        store.put_ingest_state(&IngestState { path: path_s, inode, size, offset: size, mtime })?;
        return Ok(FileReport { changed: true, ..Default::default() });
    }
    let mut start = match &state {
        // Written again without growing, or with another length before the place frag knows: all of it is read again.
        Some(s) if s.inode == inode && size >= s.offset && size != s.size && after_a_line(path, s.offset) => s.offset,
        _ => 0,
    };
    let mut parsed = adapter.parse(path, start as u64)?;
    if agent == AgentKind::Codex && start > 0
        && let Some(seg) = &seg
        && store.has_any_item(&seg.id, &parsed.items)?
    {
        // It was cut and counts from there again.
        start = 0;
        parsed = adapter.parse(path, 0)?;
    }
    if parsed.retry || parsed.paginated_unreadable {
        return Ok(FileReport { unread: true, ..Default::default() });
    }
    // Only a whole read tells that something is no longer there.
    let mut whole = !parsed.broken && (agent == AgentKind::Agy || parsed.new_offset as i64 >= size);
    let state_for = |offset: i64| IngestState { path: path_s.clone(), inode, size, offset, mtime };

    if let Some(parent) = parsed.meta.side_of.as_deref() {
        // A side question thread belongs to the session it was asked in: its questions are stored
        // under that parent, and it never becomes a session. Offset 0: it is read whole again
        // when it changes (it is short, and its header says what it is).
        store.upsert_side_questions(agent, parent, Some(revision), &parsed.side)?;
        if let Some(id) = path_id.as_deref().or(parsed.meta.native_id.as_deref()) {
            // Codex can move the rollout to archived_sessions before this scan.
            store.hide_side_copy(&segment_id(agent, id))?;
        }
        store.put_ingest_state(&state_for(0))?;
        return Ok(FileReport { changed: true, unknown_records: parsed.unknown_records, ..Default::default() });
    }

    if parsed.meta.is_subagent {
        // Offset 0 so a later change re-detects the subagent from the session header.
        store.put_ingest_state(&state_for(0))?;
        return Ok(FileReport { changed: true, unknown_records: parsed.unknown_records, ..Default::default() });
    }

    if seg.is_none() && skip_under.is_some_and(|d| parsed.meta.cwd.as_deref().is_some_and(|c| Path::new(c).starts_with(d))) {
        store.put_ingest_state(&state_for(0))?;
        return Ok(FileReport { changed: true, unknown_records: parsed.unknown_records, ..Default::default() });
    }

    let at_first_user = start == 0 || match &seg {
        Some(s) => store.segment_user_texts(&s.id, 1)?.is_empty(),
        None => true,
    };
    // Only a line frag stored a link for is its own; any other stays part of the message.
    let stored = |link: &str| store.conn
        .query_row("SELECT EXISTS(SELECT 1 FROM agent_links WHERE link=?1)", [link], |r| r.get::<_, bool>(0))
        .unwrap_or(false);
    let (continuation, link) = if at_first_user {
        // Even an unknown one marks a continuation, which is never shared by its folder.
        let quoted = parsed.items.iter().find(|item| item.kind == ItemKind::User)
            .is_some_and(|item| item.text.as_deref().and_then(noise::split_link_line).is_some());
        // Only the whole handoff line claims a link.
        let own = strip_first_user_link(&mut parsed, &stored);
        let link = parsed.developer_link.take().or(own);
        (quoted || link.is_some(), link)
    } else {
        (false, None)
    };
    // A return with news sends the line again, later in a session that is already linked.
    for item in parsed.items.iter_mut().filter(|item| item.kind == ItemKind::User) {
        strip_link(item, &stored);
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
    if purged(&native_id)? {
        return Ok(FileReport::default());
    }
    if seg.is_none() && !parsed.items.iter().any(|item| item.kind == ItemKind::User) && crate::crew::aside::starting(&store.conn, agent)? {
        // Leave the offset alone. If this is another session it will be picked up on the next scan.
        return Ok(FileReport::default());
    }
    if store.is_crew_native(agent, &native_id)? {
        store.put_ingest_state(&state_for(parsed.new_offset as i64))?;
        return Ok(FileReport { changed: true, unknown_records: parsed.unknown_records, ..Default::default() });
    }
    if seg.is_none() && parsed.items.is_empty() && parsed.meta.cwd.is_none() {
        // Nothing to show yet; keep the offset so metadata is picked up once content arrives.
        store.put_ingest_state(&state_for(start))?;
        return Ok(FileReport { changed: true, unknown_records: parsed.unknown_records, ..Default::default() });
    }
    // The first read may come before the first prompt (Codex writes its header at launch);
    // later reads start mid-file, so the title comes from the first prompt they bring.
    if parsed.meta.title.is_none()
        && let Some(s) = seg.as_ref().filter(|s| s.title.as_deref().is_none_or(|t| t.trim().is_empty()))
        && store.segment_user_texts(&s.id, 1)?.is_empty()
    {
        parsed.meta.title = curation::title_source(&parsed.items).map(|t| noise::one_line(t, 80)).filter(|t| !t.is_empty());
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
    if start == 0 {
        let copied = store.copied_refs(agent, &native_id)?;
        parsed.items.retain(|item| !copied.contains(&item.source_ref));
    }
    let inserted = match agent {
        AgentKind::Agy if whole => store.sync_chat_snapshot(&seg_id, &parsed.items)?,
        AgentKind::Codex if whole && start == 0 => store.sync_rewritten(&seg_id, &parsed.items)?,
        _ => store.insert_items(&seg_id, &parsed.items)?,
    };
    if agent == AgentKind::Codex && start == 0 {
        // The file lost its end and frag kept that: what it goes on with takes the place.
        whole &= store.last_ref(&seg_id)?.as_ref() == parsed.items.last().map(|item| &item.source_ref);
    }
    store.apply_outputs(&seg_id, &parsed.outputs)?;
    store.refresh_segment_stats(&seg_id)?;
    let new_session = seg.as_ref().is_none_or(|s| s.session_id.is_none());
    let linked = store.attach_agent_link(agent, &native_id, link.as_deref(), &seg_id)?;
    let (session_id, preserve_title) = match linked {
        Some(session) => (session, true),
        None => (store.ensure_session_for_segment(&seg_id)?, false),
    };
    // A session gets its workspace here or never: only read from its first line, with no link to
    // another session (a continuation may belong to a private one) and never after a purge. It stays
    // private until all files are read, which tell what it continues (`private_start::settle_origins`).
    if new_session && !preserve_title && !continuation && start == 0
        && let Some((cfg, paths)) = team
        && let Some(cwd) = parsed.meta.start_cwd.as_deref()
        // The oldest trace counts: a copy of an older history is older than its file.
        && let Some(started) = parsed.items.iter().filter_map(|i| i.ts).chain(parsed.meta.started_at).min()
        && !store.was_purged(&seg_id)?
        && let Some((ws, to)) = workspace::new_session_destination(cfg, paths, Path::new(cwd), started)
    {
        let tx = store.immediate_tx()?;
        if sync::here(&tx, &ws)?.is_some_and(|now| now.is(&to)) {
            store.set_session_workspace(&session_id, &ws, "private")?;
            private_start::hold_for(store, &session_id, private_start::ORIGIN, Path::new(cwd), started, Some(&to))?;
        }
        tx.commit()?;
    }
    if !preserve_title && store.session_held(&session_id)? == Some(private_start::ORIGIN) {
        // Its first prompt came after its header.
        if continuation { store.set_session_workspace(&session_id, "personal", "private")?; }
        for old in &parsed.derived_from { store.note_derived(agent, old, &native_id)?; }
    }
    if !preserve_title && let Some(title) = parsed.meta.title.as_deref()
        && (seg.as_ref().and_then(|s| s.title.as_deref()) != Some(title)
            || (parsed.meta.custom_title && start > 0 && state.as_ref().is_some_and(|s| start == s.offset)))
    {
        store.sync_title(&session_id, title)?;
    }
    store.refresh_hidden(&session_id)?;
    for next in &parsed.continued_in {
        store.note_continued(agent, &native_id, next)?;
    }
    // A rollout that is damaged, cut, or being written again, is read as a whole the next time too.
    let again = agent == AgentKind::Codex && start == 0 && seg.is_some() && !whole;
    store.put_ingest_state(&state_for(if again { 0 } else { parsed.new_offset as i64 }))?;
    Ok(FileReport { changed: true, items_inserted: inserted, unknown_records: parsed.unknown_records, ..Default::default() })
}

/// Whether a line ends at `offset`, as one did when frag read up to there.
fn after_a_line(path: &Path, offset: i64) -> bool {
    use std::os::unix::fs::FileExt;
    let mut last = [0];
    offset == 0 || std::fs::File::open(path).and_then(|file| file.read_exact_at(&mut last, offset as u64 - 1)).is_ok_and(|()| last == *b"\n")
}

/// Once files were read: who may read a new session, and which are one. Returns how many were joined.
fn finish(store: &Store, all_read: &dyn Fn(AgentKind) -> bool) -> Result<usize> {
    private_start::settle_origins(store, all_read)?;
    store.join_continued()
}

/// Takes the handoff line and the empty line after it off a user item, when its link is stored.
fn strip_link(item: &mut ParsedItem, stored: &dyn Fn(&str) -> bool) -> Option<String> {
    let text = item.text.as_deref()?;
    let (link, _) = noise::split_link_line(text)?;
    let prompt = text.strip_prefix(&noise::handoff_line(link)).filter(|_| stored(link))?;
    let prompt = match prompt {
        "" => "",
        more => more.strip_prefix("\n\n")?,
    };
    let link = link.to_string();
    if prompt.trim().is_empty() {
        item.kind = ItemKind::Injected;
        item.starts_turn = false;
        item.text = None;
    } else {
        item.text = Some(noise::user_text(prompt));
    }
    Some(link)
}

fn strip_first_user_link(parsed: &mut ParseOutput, stored: &dyn Fn(&str) -> bool) -> Option<String> {
    let link = strip_link(parsed.items.iter_mut().find(|item| item.kind == ItemKind::User)?, stored)?;
    if !parsed.meta.custom_title {
        parsed.meta.title = curation::title_source(&parsed.items).map(|t| noise::one_line(t, 80)).filter(|t| !t.is_empty());
    }
    Some(link)
}

fn native_path(adapter: &dyn Adapter, native_id: &str) -> Result<Option<PathBuf>> {
    Ok(adapter.discover()?.into_iter().find(|path| adapter.native_id_from_path(path).as_deref() == Some(native_id)))
}

pub fn import_agent(paths: &Paths, native_id: &str) -> Result<AgentKind> {
    ensure!(adapters::valid_native_id(native_id), "invalid native session id '{native_id}'");
    let mut found = None;
    for agent in AgentKind::ALL {
        if native_path(adapters::adapter(agent, paths).as_ref(), native_id)?.is_some() {
            ensure!(found.is_none(), "native id '{native_id}' matches multiple agents. Select one with --agent");
            found = Some(agent);
        }
    }
    found.with_context(|| format!("native session '{native_id}' was not found"))
}

pub fn import(store: &Store, paths: &Paths, agent: AgentKind, native_id: &str) -> Result<String> {
    ensure!(adapters::valid_native_id(native_id), "invalid native session id '{native_id}'");
    ensure!(!store.is_crew_native(agent, native_id)?, "native session '{native_id}' belongs to a crew role");
    let adapter = adapters::adapter(agent, paths);
    let path = native_path(adapter.as_ref(), native_id)?
        .with_context(|| format!("{agent} session '{native_id}' was not found"))?;
    let cfg = Config::load(paths)?;
    let extra_noise = noise::compile(&cfg.noise.extra_patterns);
    // An import brings in history; it shares none.
    ingest_file_opts(store, adapter.as_ref(), &path, &extra_noise, Some(&paths.data_dir), i64::MIN, None)?;
    let sid = store.segment(&segment_id(agent, native_id))?.and_then(|s| s.session_id)
        .with_context(|| format!("{agent} session '{native_id}' has no importable history"))?;
    store.set_keep(&sid)?;
    Ok(sid)
}

pub struct ImportCandidate {
    pub agent: AgentKind,
    pub native_id: String,
    pub date: i64,
    pub cwd: String,
    pub prompt: String,
}

pub fn older_sessions(store: &Store, paths: &Paths, agent: Option<AgentKind>, cwd: Option<&Path>) -> Result<Vec<ImportCandidate>> {
    let index_since = store.index_since()?;
    let mut sessions = Vec::new();
    for kind in AgentKind::ALL.into_iter().filter(|kind| agent.is_none_or(|a| a == *kind)) {
        let adapter = adapters::adapter(kind, paths);
        for path in adapter.discover()? {
            let Some(native_id) = adapter.native_id_from_path(&path) else { continue };
            let Ok(stamp) = file_stamp(kind, &path) else { continue };
            if stamp.mtime >= index_since && !store.was_purged(&segment_id(kind, &native_id))? || store.is_crew_native(kind, &native_id)?
                || store.segment(&segment_id(kind, &native_id))?.is_some_and(|s| s.session_id.is_some())
            {
                continue;
            }
            let Ok(mut parsed) = adapter.parse(&path, 0) else { continue };
            if parsed.retry || parsed.paginated_unreadable || parsed.meta.is_subagent || parsed.meta.side_of.is_some() {
                continue;
            }
            let directory = parsed.meta.cwd.clone().unwrap_or_default();
            if (parsed.items.is_empty() && directory.is_empty()) || Path::new(&directory).starts_with(&paths.data_dir) {
                continue;
            }
            if let Some(cwd) = cwd
                && Path::new(&directory) != cwd
                && !std::fs::canonicalize(&directory).is_ok_and(|folder| folder == cwd)
            {
                continue;
            }
            strip_first_user_link(&mut parsed, &|_| true);
            let prompt = parsed.items.iter().find(|i| i.kind == ItemKind::User)
                .and_then(|i| i.text.as_deref()).and_then(|t| t.lines().next()).unwrap_or("");
            sessions.push(ImportCandidate {
                agent: kind,
                native_id,
                date: parsed.meta.last_activity_at.or(parsed.meta.started_at).unwrap_or(stamp.mtime),
                cwd: directory,
                prompt: prompt.to_string(),
            });
        }
    }
    sessions.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| a.agent.cmp(&b.agent)).then_with(|| a.native_id.cmp(&b.native_id)));
    Ok(sessions)
}

/// A start date ahead of the clock hides every new transcript until then. It is only said.
pub fn future_start(store: &Store) -> Result<Option<String>> {
    let ahead = store.index_since()? - now_ms();
    Ok((ahead > 0).then(|| format!(
        "frag's start date is {} min in the future (was the clock wrong when the database was made?): \
         new sessions are not indexed until then",
        ahead / 60_000 + 1,
    )))
}

pub fn run(store: &Store, paths: &Paths, cfg: &Config, full: bool) -> Result<IngestReport> {
    let t0 = Instant::now();
    if full {
        store.clear_ingest_state()?;
    }
    // A new session of a team's folder is shared with the server and account joined now.
    sync::refresh_here(store, paths, cfg)?;
    let index_since = store.index_since()?;
    let noise_res = noise::compile(&cfg.noise.extra_patterns);
    let mut rep = IngestReport::default();
    // Once per start of frag, not on every pass of the list.
    static SAID: AtomicBool = AtomicBool::new(false);
    if let Some(warning) = future_start(store)?
        && !SAID.swap(true, Ordering::Relaxed)
    {
        rep.errors.push(warning);
    }
    // The old file of Claude names the new one. Codex names the old thread in the new file, and Agy knows none.
    let mut claude_read = true;
    for kind in AgentKind::ALL {
        let adapter = adapters::adapter(kind, paths);
        let files = match adapter.discover() {
            Ok(f) => f,
            Err(e) => {
                claude_read &= kind != AgentKind::Claude;
                rep.errors.push(format!("{kind}: discover: {e:#}"));
                continue;
            }
        };
        for f in files {
            rep.files_seen += 1;
            match ingest_file_opts(store, adapter.as_ref(), &f, &noise_res, Some(&paths.data_dir), index_since, Some((cfg, paths))) {
                Ok(r) => {
                    claude_read &= kind != AgentKind::Claude || !r.unread;
                    if r.changed {
                        rep.files_changed += 1;
                    } else {
                        rep.files_skipped += 1;
                    }
                    rep.items_inserted += r.items_inserted;
                    rep.unknown_records += r.unknown_records;
                }
                Err(e) => {
                    claude_read &= kind != AgentKind::Claude;
                    rep.errors.push(format!("{}: {e:#}", f.display()));
                }
            }
        }
    }
    if let Err(e) = fill_missing_titles(store) {
        rep.errors.push(format!("titles: {e:#}"));
    }
    if let Err(e) = sync_codex_names(store, paths.agent_root(AgentKind::Codex)) {
        rep.errors.push(format!("codex names: {e:#}"));
    }
    if let Err(e) = sync_claude_btw(store, paths.agent_root(AgentKind::Claude)) {
        rep.errors.push(format!("claude /btw: {e:#}"));
    }
    let joined = finish(store, &|agent| agent != AgentKind::Claude || claude_read).unwrap_or_else(|e| {
        rep.errors.push(format!("continued sessions: {e:#}"));
        0
    });
    if rep.files_changed + joined > 0 {
        store.refresh_copies()?;
    }
    // A database that cannot be written holds back no pass.
    let _ = store.set_indexed(now_ms());
    rep.elapsed = t0.elapsed();
    Ok(rep)
}

/// Reads what the native files of one session hold now, before an agent takes it over: its own files first, then those
/// frag does not know yet, as the session may go on in one. False when that was not all of it. When the session runs on in
/// another one, `resolve_session` leads there.
pub(crate) fn run_session(store: &Store, paths: &Paths, cfg: &Config, session: &str, until: Instant) -> Result<bool> {
    sync::refresh_here(store, paths, cfg)?;
    let (index_since, noise_res) = (store.index_since()?, noise::compile(&cfg.noise.extra_patterns));
    let (mut whole, mut changed) = (true, false);
    // Whether all that stands in the file is read.
    let mut read = |adapter: &dyn Adapter, path: &Path| {
        ingest_file_opts(store, adapter, path, &noise_res, Some(&paths.data_dir), index_since, Some((cfg, paths))).is_ok_and(|r| {
            changed |= r.changed;
            !r.unread
        })
    };
    let mut segments = store.session_segments(session)?;
    let own = |read: &mut dyn FnMut(&dyn Adapter, &Path) -> bool, segments: &[SegmentRow]| segments.iter().fold(true, |whole, segment| {
        let path = Path::new(&segment.transcript_path);
        whole & (!path.is_file() || (Instant::now() < until && read(adapters::adapter(segment.agent, paths).as_ref(), path)))
    });
    whole &= own(&mut read, &segments);
    // An older file that cannot be read has nothing of this session.
    let began = segments.iter().filter_map(|s| s.started_at).min().unwrap_or(0);
    let newer = |agent, path: &Path| file_stamp(agent, path).is_ok_and(|stamp| stamp.mtime >= began - 1000);
    let known: HashSet<String> = store.conn.prepare("SELECT transcript_path FROM segments WHERE session_id IS NOT NULL")?
        .query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
    for kind in AgentKind::ALL {
        let adapter = adapters::adapter(kind, paths);
        let Ok(files) = adapter.discover() else {
            whole = false;
            continue;
        };
        for path in files.iter().filter(|path| !known.contains(path.to_string_lossy().as_ref())) {
            if Instant::now() >= until {
                whole = false;
                break;
            }
            whole &= read(adapter.as_ref(), path) || !newer(kind, path);
        }
    }
    // Other known files were not read, so nothing is shared here: the next `run` does that.
    let mut joined = 0;
    loop {
        let more = finish(store, &|_| false)?;
        joined += more;
        if more == 0 { break; }
        // The session may have got one that was known, with turns since.
        let now = store.session_segments(&store.resolve_session(session)?)?;
        let new: Vec<_> = now.iter().filter(|s| segments.iter().all(|known| known.id != s.id)).cloned().collect();
        whole &= own(&mut read, &new);
        segments = now;
    }
    if joined > 0 || changed { store.refresh_copies()?; }
    Ok(whole)
}

/// `run_session` on a thread and a connection of its own, so that nobody waits longer than he wants.
pub fn read_session(paths: &Paths, cfg: &Config, session: &str, limit: Duration) -> Receiver<Result<bool>> {
    let (done, result) = std::sync::mpsc::channel();
    let (paths, cfg, session, until) = (paths.clone(), cfg.clone(), session.to_owned(), Instant::now() + limit);
    std::thread::spawn(move || {
        let _ = done.send(Store::open(&paths.db).and_then(|store| run_session(&store, &paths, &cfg, &session, until)));
    });
    result
}

/// `run` in the same way: what an answer about all sessions needs. It reads on when nobody waits any more.
pub fn read_all(paths: &Paths, cfg: &Config) -> Receiver<Result<bool>> {
    let (done, result) = std::sync::mpsc::channel();
    let (paths, cfg) = (paths.clone(), cfg.clone());
    std::thread::spawn(move || {
        let _ = done.send(Store::open(&paths.db).and_then(|store| run(&store, &paths, &cfg, false)).map(|_| true));
    });
    result
}

/// Claude Code keeps a `/btw` side question only in its prompt history (`history.jsonl` in
/// Claude's home), never its answer. Reads the lines added since the last run; returns how many
/// questions it stored.
pub fn sync_claude_btw(store: &Store, claude_root: &Path) -> Result<usize> {
    let path = claude_root.join("history.jsonl");
    let Ok(md) = std::fs::metadata(&path) else { return Ok(0) };
    let (inode, size, mtime) = (md.ino() as i64, md.len() as i64, md.mtime() * 1000 + md.mtime_nsec() / 1_000_000);
    let path_s = path.to_string_lossy().into_owned();
    let state = store.ingest_state(&path_s)?;
    if let Some(s) = &state
        && s.inode == inode && s.size == size && s.mtime == mtime
    {
        return Ok(0);
    }
    // A new or shortened file is read from the start; the rows are keyed, so nothing doubles.
    let from = match &state {
        Some(s) if s.inode == inode && size >= s.offset => s.offset,
        _ => 0,
    };
    let (questions, offset) = adapters::claude::btw_questions(&path, from as u64)?;
    let mut stored = 0;
    for (sid, qa) in &questions {
        stored += store.upsert_side_questions(AgentKind::Claude, sid, None, std::slice::from_ref(qa))?;
    }
    store.put_ingest_state(&IngestState { path: path_s, inode, size, offset: offset as i64, mtime })?;
    Ok(stored)
}

/// Native segments read before their first prompt never got a title; give them one.
fn fill_missing_titles(store: &Store) -> Result<()> {
    for (seg_id, session_id) in store.untitled_segments()? {
        let texts = store.segment_user_texts(&seg_id, 20)?;
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let Some(title) = curation::title_from(&refs).map(|t| noise::one_line(t, 80)).filter(|t| !t.is_empty()) else {
            continue;
        };
        store.set_segment_title(&seg_id, &title)?;
        store.sync_session_title(&session_id)?;
    }
    Ok(())
}

/// Codex keeps thread names only in `session_index.jsonl` (the last line per id wins). Its own
/// name is the first prompt cut short; any other name is a rename and becomes the title.
fn sync_codex_names(store: &Store, codex_root: &Path) -> Result<()> {
    let Ok(text) = std::fs::read_to_string(codex_root.join("session_index.jsonl")) else {
        return Ok(());
    };
    let mut names: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if let (Some(id), Some(name)) = (v["id"].as_str(), v["thread_name"].as_str()) {
            names.insert(id.to_string(), name.trim().to_string());
        }
    }
    for (id, name) in names {
        if name.is_empty() {
            continue;
        }
        let Some(seg) = store.segment(&crate::store::segment_id(AgentKind::Codex, &id))? else { continue };
        let Some(session_id) = seg.session_id.as_deref() else { continue };
        if seg.title.as_deref() == Some(name.as_str()) {
            continue;
        }
        let first = store.segment_user_texts(&seg.id, 1)?;
        if first.first().is_none_or(|t| is_auto_name(&name, t)) {
            continue;
        }
        store.set_segment_title(&seg.id, &name)?;
        store.sync_session_title(session_id)?;
    }
    Ok(())
}

/// Whether `name` is Codex's default thread name for a thread that starts with `prompt`.
fn is_auto_name(name: &str, prompt: &str) -> bool {
    let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let prompt = squash(prompt);
    match name.strip_suffix('…') {
        Some(stem) => {
            let stem = squash(stem);
            !stem.is_empty() && prompt.starts_with(&stem)
        }
        None => squash(name) == prompt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{claude::ClaudeAdapter, codex::CodexAdapter};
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
    fn older_files_are_skipped() -> Result<()> {
        use std::fs::{File, FileTimes};
        use std::time::{Duration, UNIX_EPOCH};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join(format!("{}.jsonl", nid("older")));
        let adapter = ClaudeAdapter::new(dir.path().into());
        std::fs::write(&path, format!("{U1}\n"))?;
        let cutoff = crate::model::now_ms();
        File::open(&path)?.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(10)))?;
        let store = Store::open_in_memory()?;
        store.set_index_since(cutoff)?;
        assert!(!ingest_file(&store, &adapter, &path)?.changed);
        assert!(store.ingest_state(&path.to_string_lossy())?.is_none());
        assert_eq!(store.count_sessions(&SessionFilter { visibility: Visibility::Any, ..Default::default() })?, 0);

        let mut file = std::fs::OpenOptions::new().append(true).open(&path)?;
        writeln!(file, "{A1}")?;
        file.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_millis(cutoff as u64 + 1)))?;
        assert_eq!(ingest_file(&store, &adapter, &path)?.items_inserted, 3);
        Ok(())
    }

    #[test]
    fn agy_wal_can_make_an_old_database_eligible() -> Result<()> {
        use std::fs::{File, FileTimes};
        use std::time::{Duration, UNIX_EPOCH};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join(format!("{}.db", nid("agy")));
        let wal = path.with_extension("db-wal");
        let db = rusqlite::Connection::open(&path)?;
        db.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE steps(idx INT, step_type INT, status INT, step_format INT, metadata BLOB, step_payload BLOB);
            INSERT INTO steps VALUES (1, 15, 3, 0, NULL, x'a201040a026869');")?;
        let old = FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(10));
        File::open(&path)?.set_times(old)?;
        File::open(&wal)?.set_times(old)?;
        let store = Store::open_in_memory()?;
        let since = crate::model::now_ms();
        store.set_index_since(since)?;
        let adapter = adapters::agy::AgyAdapter::new(dir.path().into());
        assert!(!ingest_file(&store, &adapter, &path)?.changed);
        assert!(store.ingest_state(&path.to_string_lossy())?.is_none());
        let newer = UNIX_EPOCH + Duration::from_millis(since as u64 + 1);
        File::open(&wal)?.set_times(FileTimes::new().set_modified(newer))?;
        assert_eq!(ingest_file(&store, &adapter, &path)?.items_inserted, 1);
        Ok(())
    }

    /// A reader of the database can leave an empty WAL with the time of its visit.
    #[test]
    fn an_empty_agy_wal_is_no_new_writing() -> Result<()> {
        use std::fs::{File, FileTimes};
        use std::time::{Duration, UNIX_EPOCH};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join(format!("{}.db", nid("agy")));
        let db = rusqlite::Connection::open(&path)?;
        db.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE steps(idx INT, step_type INT, status INT, step_format INT, metadata BLOB, step_payload BLOB);
            INSERT INTO steps VALUES (1, 15, 3, 0, NULL, x'a201040a026869');")?;
        drop(db);
        File::open(&path)?.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(10)))?;
        let store = Store::open_in_memory()?;
        store.set_index_since(crate::model::now_ms() - 1000)?;
        File::create(path.with_extension("db-wal"))?;
        let adapter = adapters::agy::AgyAdapter::new(dir.path().into());
        assert!(!ingest_file(&store, &adapter, &path)?.changed);
        assert!(store.ingest_state(&path.to_string_lossy())?.is_none());
        Ok(())
    }

    #[test]
    fn indexed_link_preserves_a_user_move() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id = nid("move");
        let path = dir.path().join(format!("{id}.jsonl"));
        let adapter = adapters::claude::ClaudeAdapter::new(dir.path().into());
        let store = Store::open_in_memory()?;
        store.set_index_since(0)?;
        let original = store.create_session("original", "/w", "frag")?;
        let chosen = store.create_session("chosen", "/w", "external")?;
        store.conn.execute(
            "INSERT INTO agent_links(link, session_id, agent, native_id, created_at) VALUES('9c1e44d0', ?1, 'claude', ?2, 0)",
            rusqlite::params![original, id],
        )?;
        std::fs::write(&path, format!("{U1}\n"))?;
        ingest_file(&store, &adapter, &path)?;
        let seg = segment_id(AgentKind::Claude, &id);
        assert_eq!(store.segment(&seg)?.unwrap().session_id.as_deref(), Some(original.as_str()));
        store.attach_segment(&seg, &chosen)?;

        let later = U1.replace("u1", "u2").replace("hello pelican", "work after moving");
        std::fs::OpenOptions::new().append(true).open(&path)?.write_all(format!("{later}\n").as_bytes())?;
        ingest_file(&store, &adapter, &path)?;
        assert_eq!(store.segment(&seg)?.unwrap().session_id.as_deref(), Some(chosen.as_str()));
        assert!(store.session_items(&chosen, false)?.iter().any(|i| i.text.as_deref() == Some("work after moving")));
        Ok(())
    }

    #[test]
    fn index_strips_only_our_stored_link_and_separator() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id = nid("marker");
        let path = dir.path().join(format!("{id}.jsonl"));
        let adapter = adapters::claude::ClaudeAdapter::new(dir.path().into());
        let store = Store::open_in_memory()?;
        store.set_index_since(0)?;
        let sid = store.create_session("linked", "/w", "frag")?;
        store.conn.execute(
            "INSERT INTO agent_links(link, session_id, agent, native_id, created_at) VALUES('9c1e44d0', ?1, 'claude', ?2, 0)",
            rusqlite::params![sid, id],
        )?;
        let prompts = [
            ("[frag:aaaaaaaa] Call the frag tool session_handoff with link \"aaaaaaaa\" first.\n\nUnknown link", false),
            ("[frag:9c1e44d0] ordinary mention\n\nKnown link", false),
            ("[frag:9c1e44d0] Call the frag tool session_handoff with link \"9c1e44d0\" first.\n\n\n\tExact prompt\n", true),
        ];
        let mut lines = String::new();
        for (i, (prompt, _)) in prompts.iter().enumerate() {
            let mut record: serde_json::Value = serde_json::from_str(U1)?;
            record["uuid"] = format!("prompt-{i}").into();
            record["message"]["content"] = (*prompt).into();
            lines.push_str(&format!("{record}\n"));
        }
        std::fs::write(&path, lines)?;
        ingest_file(&store, &adapter, &path)?;
        let found: Vec<String> = store.session_items(&sid, false)?.into_iter().filter_map(|i| i.text).collect();
        for (prompt, wrapped) in prompts {
            let expected = if wrapped { "\n\tExact prompt\n" } else { prompt };
            assert!(found.iter().any(|text| text == expected), "{found:?}");
        }
        Ok(())
    }

    #[test]
    fn a_quoted_link_line_does_not_claim_the_link() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::with_home(dir.path());
        let store = Store::open_in_memory()?;
        store.set_index_since(0)?;
        let sid = store.create_session("Waiting", "/w", "frag")?;
        store.conn.execute(
            "INSERT INTO agent_links(link, session_id, agent, created_at) VALUES('9c1e44d0',?1,'claude',0)", [&sid])?;
        let id = nid("quote");
        let path = paths.agent_root(AgentKind::Claude).join(format!("projects/w/{id}.jsonl"));
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(path, format!("{}\n", U1.replace("hello pelican", "[frag:9c1e44d0] why is this here?")))?;
        run(&store, &paths, &Config::default(), false)?;
        assert_ne!(store.segment(&segment_id(AgentKind::Claude, &id))?.unwrap().session_id.as_deref(), Some(sid.as_str()));
        let claimed: Option<String> = store.conn
            .query_row("SELECT native_id FROM agent_links WHERE link='9c1e44d0'", [], |r| r.get(0))?;
        assert_eq!(claimed, None);
        Ok(())
    }

    #[test]
    fn a_start_date_in_the_future_is_said_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::with_home(dir.path());
        let store = Store::open_in_memory()?;
        assert_eq!(future_start(&store)?, None);
        // Not a whole number of minutes: the warning names them, and time passes between two calls.
        let ahead = crate::model::now_ms() + 3 * 3_600_000 + 30_000;
        store.set_index_since(ahead)?;
        let warning = future_start(&store)?.unwrap();
        assert!(warning.contains("in the future"), "{warning}");
        assert_eq!(run(&store, &paths, &Config::default(), false)?.errors, [warning]);
        assert!(run(&store, &paths, &Config::default(), false)?.errors.is_empty());
        assert_eq!(store.index_since()?, ahead);
        Ok(())
    }

    #[test]
    fn link_line_attaches_the_native_session() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::with_home(dir.path());
        let store = Store::open_in_memory()?;
        store.set_index_since(0)?;
        let cfg = Config::default();
        for (agent, id, link) in [(AgentKind::Claude, nid("link"), "9c1e44d0"), (AgentKind::Codex, nid("dev"), "098765ab")] {
            let sid = store.create_session("Keep this title", "/w", "frag")?;
            store.conn.execute(
                "INSERT INTO agent_links(link, session_id, agent, created_at) VALUES(?1,?2,?3,0)",
                rusqlite::params![link, sid, agent.as_str()],
            )?;
            let path = if agent == AgentKind::Claude {
                paths.agent_root(agent).join(format!("projects/w/{id}.jsonl"))
            } else {
                paths.agent_root(agent).join(format!("sessions/rollout-2026-12-02T12-28-43-{id}.jsonl"))
            };
            std::fs::create_dir_all(path.parent().unwrap())?;
            let lines = if agent == AgentKind::Claude {
                U1.replace("hello pelican", &format!("[frag:{link}] Call the frag tool session_handoff with link \\\"{link}\\\" first.\\n\\nActual prompt"))
            } else {
                use serde_json::json;
                [
                    json!({"type":"session_meta","payload":{"cwd":"/w","history_mode":"paginated"}}),
                    json!({"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":format!("User instructions\n[frag:{link}] Call handoff first.")}]}}),
                    json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Actual prompt"}]}}),
                ].iter().map(ToString::to_string).collect::<Vec<_>>().join("\n")
            };
            std::fs::write(path, format!("{lines}\n"))?;
            run(&store, &paths, &cfg, false)?;
            assert_eq!(store.segment(&segment_id(agent, &id))?.unwrap().session_id.as_deref(), Some(sid.as_str()));
            let updated: String = store.conn.query_row("SELECT native_id FROM agent_links WHERE link=?1", [link], |r| r.get(0))?;
            assert_eq!(updated, id);
            assert_eq!(store.session(&sid)?.title, "Keep this title");
            let items = store.session_items(&sid, false)?;
            assert!(items.iter().all(|i| !i.text.as_deref().unwrap_or("").contains("[frag:")));
            assert!(items.iter().any(|i| i.kind == ItemKind::User && i.text.as_deref() == Some("Actual prompt")));
        }

        // A return with news sends the line again, later in the same native session.
        let id = nid("link");
        let path = paths.agent_root(AgentKind::Claude).join(format!("projects/w/{id}.jsonl"));
        let later = U1.replace("u1", "u9").replace("hello pelican", "[frag:9c1e44d0] Call the frag tool session_handoff with link \\\"9c1e44d0\\\" first.\\n\\nAnd the news");
        std::fs::OpenOptions::new().append(true).open(&path)?.write_all(format!("{later}\n").as_bytes())?;
        run(&store, &paths, &cfg, false)?;
        let sid = store.segment(&segment_id(AgentKind::Claude, &id))?.unwrap().session_id.unwrap();
        let items = store.session_items(&sid, false)?;
        assert!(items.iter().all(|i| !i.text.as_deref().unwrap_or("").contains("[frag:")), "{items:?}");
        assert!(items.iter().any(|i| i.text.as_deref() == Some("And the news")), "{items:?}");

        let id = nid("other");
        let path = paths.agent_root(AgentKind::Claude).join(format!("projects/w/{id}.jsonl"));
        std::fs::write(path, format!("{}\n", U1.replace("hello pelican", r"[frag:aaaaaaaa]\nUnlinked prompt")))?;
        run(&store, &paths, &cfg, true)?;
        let sid = store.segment(&segment_id(AgentKind::Claude, &id))?.unwrap().session_id.unwrap();
        assert!(store.session(&sid)?.title.starts_with("[frag:aaaaaaaa]"), "a line frag stored no link for stays");
        Ok(())
    }

    #[test]
    fn crew_role_sessions_stay_hidden() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id = nid("role");
        let path = dir.path().join(format!("{id}.jsonl"));
        std::fs::write(&path, format!("{U1}\n"))?;
        let store = Store::open_in_memory()?;
        store.set_index_since(0)?;
        store.conn.execute("INSERT INTO crew_native_sessions VALUES ('claude', ?1, 'crew', 'executor')", [&id])?;
        ingest_file(&store, &ClaudeAdapter::new(dir.path().into()), &path)?;
        assert!(store.segment(&segment_id(AgentKind::Claude, &id))?.is_none());
        assert!(store.list_sessions(&SessionFilter { visibility: Visibility::Any, ..Default::default() })?.is_empty());
        Ok(())
    }

    #[test]
    fn btw_is_invisible_from_startup_through_purge() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let native = nid("btw");
        let path = dir.path().join(format!("{native}.jsonl"));
        let adapter = ClaudeAdapter::new(dir.path().into());
        let store = Store::open_in_memory()?;
        let sid = store.create_session("crew", "/w", "frag")?;
        let conn = &store.conn;
        conn.execute("INSERT INTO asides(session_id,agent,model,effort,created_at) VALUES(?1,'claude','','',0)", [&sid])?;
        conn.execute("INSERT INTO aside_messages(aside_id,kind,text,at,state) VALUES(1,'question','why',1,'running')", [])?;
        // A header can be indexed before the driver has returned the native id.
        std::fs::write(&path, format!("{A1}\n"))?;
        ingest_file(&store, &adapter, &path)?;
        assert!(store.segment(&segment_id(AgentKind::Claude, &native))?.is_none());
        conn.execute("UPDATE asides SET native_id=?1", [&native])?;
        std::fs::write(&path, format!("{U1}\n"))?;
        ingest_file(&store, &adapter, &path)?;
        assert!(store.segment(&segment_id(AgentKind::Claude, &native))?.is_none());
        conn.execute("DELETE FROM sessions WHERE id=?1", [&sid])?;
        std::fs::write(&path, format!("{U1}\n{A1}\n"))?;
        ingest_file(&store, &adapter, &path)?;
        assert!(store.list_sessions(&SessionFilter { visibility: Visibility::Any, ..Default::default() })?.is_empty());
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM aside_messages", [], |r| r.get::<_, i64>(0))?, 0);
        Ok(())
    }

    #[test]
    fn incremental_ingest() {
        let d = tempfile::tempdir().unwrap();
        let proj = d.path().join("projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        let f = proj.join(format!("{}.jsonl", nid("sid1")));
        std::fs::write(&f, format!("{U1}\n{A1}\n")).unwrap();
        let store = Store::open_in_memory().unwrap();
        store.set_index_since(0).unwrap();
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
    fn codex_title_after_header_only_read_and_rename_from_index() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        let day = paths.agent_root(AgentKind::Codex).join("sessions/2026/12/02");
        std::fs::create_dir_all(&day).unwrap();
        let id = "01a23683-9665-7993-8416-c6c3be934024";
        let f = day.join(format!("rollout-2026-12-02T12-28-43-{id}.jsonl"));
        let meta = format!(r#"{{"timestamp":"2026-12-02T11:28:43.000Z","ordinal":0,"type":"session_meta","payload":{{"id":"{id}","cwd":"/w","source":"cli"}}}}"#);
        // Codex writes its header at launch: the first read has no prompt.
        std::fs::write(&f, format!("{meta}\n")).unwrap();
        let store = Store::open_in_memory().unwrap();
        store.set_index_since(0).unwrap();
        let cfg = Config::default();
        run(&store, &paths, &cfg, false).unwrap();
        let msg = r#"{"timestamp":"2026-12-02T11:30:16.000Z","ordinal":1,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"$omarchy look at the new release candidate please"}]}}"#;
        let mut fh = std::fs::OpenOptions::new().append(true).open(&f).unwrap();
        writeln!(fh, "{msg}").unwrap();
        drop(fh);
        run(&store, &paths, &cfg, false).unwrap();
        let seg = store.segment(&segment_id(AgentKind::Codex, id)).unwrap().unwrap();
        assert_eq!(seg.title.as_deref(), Some("$omarchy look at the new release candidate please"));
        let sid = seg.session_id.unwrap();
        assert_eq!(store.session(&sid).unwrap().title, "$omarchy look at the new release candidate please");

        // Codex's own name (the prompt cut short) changes nothing; a rename does.
        let index = paths.agent_root(AgentKind::Codex).join("session_index.jsonl");
        std::fs::write(&index, format!("{{\"id\":\"{id}\",\"thread_name\":\"$omarchy look at the new…\"}}\n")).unwrap();
        run(&store, &paths, &cfg, false).unwrap();
        assert_eq!(store.session(&sid).unwrap().title, "$omarchy look at the new release candidate please");
        let mut fh = std::fs::OpenOptions::new().append(true).open(&index).unwrap();
        writeln!(fh, "{{\"id\":\"{id}\",\"thread_name\":\"omarchy4.6.rc2\"}}").unwrap();
        drop(fh);
        run(&store, &paths, &cfg, false).unwrap();
        assert_eq!(store.session(&sid).unwrap().title, "omarchy4.6.rc2");
    }

    #[test]
    fn codex_side_chat_lands_under_its_parent_session() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        let day = paths.agent_root(AgentKind::Codex).join("sessions/2026/12/10");
        let archive = paths.agent_root(AgentKind::Codex).join("archived_sessions");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::create_dir_all(&archive).unwrap();
        let parent = "01a26074-0000-7000-8000-000000000001";
        let side = "01a26075-0000-7000-8000-000000000002";
        let rec = |sec: u32, ty: &str, payload: String| {
            format!(r#"{{"timestamp":"2026-12-10T14:00:{sec:02}.000Z","ordinal":{sec},"type":"{ty}","payload":{payload}}}"#)
        };
        let msg = |sec: u32, role: &str, text: &str| {
            let kind = if role == "assistant" { "output_text" } else { "input_text" };
            rec(sec, "response_item", format!(r#"{{"type":"message","role":"{role}","content":[{{"type":"{kind}","text":"{text}"}}]}}"#))
        };
        let lines = [
            rec(0, "session_meta", format!(r#"{{"id":"{parent}","cwd":"/w","source":"cli","thread_source":"user"}}"#)),
            msg(1, "user", "first prompt about pelicans"),
            msg(2, "assistant", "first reply"),
            msg(40, "user", "second prompt"),
            msg(41, "assistant", "second reply"),
        ];
        std::fs::write(day.join(format!("rollout-2026-12-10T14-00-00-{parent}.jsonl")), lines.join("\n") + "\n").unwrap();
        let mut side_lines = vec![
            rec(30, "session_meta", format!(r#"{{"id":"{side}","forked_from_id":"{parent}","cwd":"/w","source":"vscode","thread_source":"tui_side_chat"}}"#)),
            msg(30, "user", "Side conversation boundary.\\n\\nEverything before this boundary is inherited history."),
            msg(31, "user", "what is 2+2? answer FOUR-SIDE"),
        ];
        let open = day.join(format!("rollout-2026-12-10T14-00-30-{side}.jsonl"));
        std::fs::write(&open, side_lines.join("\n") + "\n").unwrap();
        let store = Store::open_in_memory().unwrap();
        store.set_index_since(0).unwrap();
        let cfg = Config::default();
        let all = SessionFilter { visibility: Visibility::Any, ..Default::default() };
        run(&store, &paths, &cfg, false).unwrap();
        assert_eq!(store.list_sessions(&all).unwrap().len(), 1, "a side chat is never a session");
        assert!(store.segment(&segment_id(AgentKind::Codex, side)).unwrap().is_none());
        let sid = store.segment(&segment_id(AgentKind::Codex, parent)).unwrap().unwrap().session_id.unwrap();
        let rows = store.side_questions(&sid).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].question.as_str(), rows[0].answer.as_deref(), rows[0].turn), ("what is 2+2? answer FOUR-SIDE", None, 1));

        // Answered, then closed: Codex moves the rollout to the archive. The answer is filled in.
        side_lines.push(msg(32, "assistant", "FOUR-SIDE"));
        side_lines.push(msg(45, "user", "and the sky?"));
        std::fs::remove_file(&open).unwrap();
        let closed = archive.join(open.file_name().unwrap());
        std::fs::write(&closed, side_lines.join("\n") + "\n").unwrap();
        run(&store, &paths, &cfg, false).unwrap();
        assert_eq!(store.list_sessions(&all).unwrap().len(), 1);
        let rows = store.side_questions(&sid).unwrap();
        let got: Vec<(i64, &str, Option<&str>)> = rows.iter().map(|r| (r.turn, r.question.as_str(), r.answer.as_deref())).collect();
        assert_eq!(got, [(1, "what is 2+2? answer FOUR-SIDE", Some("FOUR-SIDE")), (2, "and the sky?", None)]);
        assert!(rows.iter().all(|r| r.agent == AgentKind::Codex && r.segment_id == segment_id(AgentKind::Codex, parent)));
        // Side questions stay separate from the main conversation.
        assert!(store.session_items(&sid, false).unwrap().iter().all(|i| !i.text.as_deref().unwrap_or("").contains("SIDE")));

        // The rows outlive the file.
        std::fs::remove_file(&closed).unwrap();
        run(&store, &paths, &cfg, true).unwrap();
        assert_eq!(store.side_questions(&sid).unwrap().len(), 2);
    }

    #[test]
    fn claude_btw_questions_come_from_its_prompt_history() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        let proj = paths.agent_root(AgentKind::Claude).join("projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        let sid1 = nid("btw1");
        std::fs::write(proj.join(format!("{sid1}.jsonl")), format!("{U1}\n{A1}\n")).unwrap();
        // U1 was said at 1790953051694 ms (2026-10-02T14:57:31.694Z).
        let line = |text: &str, ts: i64, sid: &str| format!(r#"{{"display":"{text}","pastedContents":{{}},"timestamp":{ts},"project":"/w","sessionId":"{sid}"}}"#);
        let history = paths.agent_root(AgentKind::Claude).join("history.jsonl");
        let first = [line("hello pelican", 1_790_953_051_000, &sid1), line("/btw what is 2+2? answer FOUR-SIDE", 1_790_953_060_000, &sid1)];
        std::fs::write(&history, first.join("\n") + "\n").unwrap();
        let store = Store::open_in_memory().unwrap();
        store.set_index_since(0).unwrap();
        let cfg = Config::default();
        run(&store, &paths, &cfg, false).unwrap();
        let sid = store.segment(&format!("claude:{sid1}")).unwrap().unwrap().session_id.unwrap();
        let rows = store.side_questions(&sid).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].question.as_str(), rows[0].answer.as_deref(), rows[0].turn), ("what is 2+2? answer FOUR-SIDE", None, 1));
        assert_eq!(rows[0].id, format!("claude:{sid1}@1790953060000"));
        assert_eq!(sync_claude_btw(&store, paths.agent_root(AgentKind::Claude)).unwrap(), 0, "nothing new");
        // Only the new lines are read; a question of a session frag does not know yet waits.
        let mut fh = std::fs::OpenOptions::new().append(true).open(&history).unwrap();
        writeln!(fh, "{}", line("/btw before the first prompt", 1_790_953_000_000, &sid1)).unwrap();
        writeln!(fh, "{}", line("/btw elsewhere", 1_790_953_070_000, &nid("btw2"))).unwrap();
        drop(fh);
        assert_eq!(sync_claude_btw(&store, paths.agent_root(AgentKind::Claude)).unwrap(), 2);
        let turns: Vec<i64> = store.side_questions(&sid).unwrap().iter().map(|r| r.turn).collect();
        assert_eq!(turns, [0, 1]);
        let n: i64 = store.conn.query_row("SELECT COUNT(*) FROM side_questions", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3);
    }

    #[test]
    fn auto_names() {
        assert!(is_auto_name("fix  the …", "fix the login bug"));
        assert!(is_auto_name("short prompt", "short prompt"));
        assert!(!is_auto_name("omarchy4.6.rc2", "$omarchy look at it"));
        // A rename to a prefix of the prompt is still a rename.
        assert!(!is_auto_name("fix", "fix the login bug"));
    }

    #[test]
    fn session_folder_follows_claude_cd_and_latest_segment() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join(format!("{}.jsonl", nid("move")));
        let store = Store::open_in_memory().unwrap();
        store.set_index_since(0).unwrap();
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

    /// A Claude session that went to the background: its last lines stand at the start of the new file too.
    struct Continued {
        _home: tempfile::TempDir,
        paths: Paths,
        store: Store,
    }

    impl Continued {
        const U3: &str = r#"{"type":"user","message":{"role":"user","content":"and in the background"},"uuid":"u4","timestamp":"2026-10-02T15:10:00.000Z","cwd":"/w"}"#;

        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let paths = Paths::with_home(home.path());
            std::fs::create_dir_all(paths.agent_root(AgentKind::Claude).join("projects/-w")).unwrap();
            let store = Store::open_in_memory().unwrap();
            store.set_index_since(0).unwrap();
            let c = Continued { _home: home, paths, store };
            c.write("old", &[U1, A1, R1, &U2.replace("STATUSLINE ping", "second")]);
            c.write("new", &[A1, R1, &U2.replace("STATUSLINE ping", "second"), Self::U3]);
            c.scan();
            assert_eq!(c.sessions().len(), 2);
            c
        }

        fn write(&self, name: &str, lines: &[&str]) {
            let file = self.paths.agent_root(AgentKind::Claude).join(format!("projects/-w/{}.jsonl", nid(name)));
            std::fs::write(file, lines.join("\n") + "\n").unwrap();
        }

        fn leave(&self) {
            self.put_leave();
            self.scan();
        }

        /// Claude's last word in the old file.
        fn put_leave(&self) {
            let file = self.paths.agent_root(AgentKind::Claude).join(format!("projects/-w/{}.jsonl", nid("old")));
            let line = format!(r#"{{"type":"continued-in","timestamp":"2026-10-02T15:00:00.000Z","sessionId":"{}","continuedInSessionId":"{}"}}"#, nid("old"), nid("new"));
            writeln!(std::fs::OpenOptions::new().append(true).open(file).unwrap(), "{line}").unwrap();
        }

        fn scan(&self) {
            let report = run(&self.store, &self.paths, &Config::default(), false).unwrap();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
        }

        fn sessions(&self) -> Vec<String> {
            let any = SessionFilter { visibility: Visibility::Any, ..Default::default() };
            self.store.list_sessions(&any).unwrap().into_iter().map(|s| s.id).collect()
        }

        fn of(&self, name: &str) -> String {
            self.store.segment(&segment_id(AgentKind::Claude, &nid(name))).unwrap().unwrap().session_id.unwrap()
        }

        fn start(&self, name: &str) {
            self.store.conn.execute(
                "INSERT INTO starts(id, session_id, agent, native_id, cwd, started_at, recorded_at) VALUES(?1, ?2, 'claude', ?3, '/w', 0, 0)",
                [name, &self.of(name), &nid(name)]).unwrap();
        }

        /// One session, each line once, and the new file is the one that opens.
        fn assert_joined(&self, id: &str) {
            assert_eq!(self.sessions(), [id]);
            assert_eq!(self.store.session(id).unwrap().chain, [AgentKind::Claude]);
            let texts: Vec<_> = self.store.session_items(id, false).unwrap().into_iter()
                .filter(|i| i.kind == ItemKind::User).map(|i| (i.turn, i.text.unwrap())).collect();
            assert_eq!(texts, [(1, "hello pelican".into()), (2, "second".into()), (3, "and in the background".into())]);
            let turns: Vec<_> = self.store.session_segments(id).unwrap().iter().map(|s| (s.id.clone(), s.turns)).collect();
            assert_eq!(turns, [("old", 2), ("new", 1)].map(|(name, n)| (segment_id(AgentKind::Claude, &nid(name)), n)));
            assert_eq!(crate::open::current(&self.paths, &self.store, id, AgentKind::Claude).unwrap().unwrap().native_id, nid("new"));
        }
    }

    #[test]
    fn a_session_that_went_to_the_background_stays_one() {
        let c = Continued::new();
        let old = c.of("old");
        c.leave();
        c.assert_joined(&old);
        // Read again from the start, the copied lines stay out.
        run(&c.store, &c.paths, &Config::default(), true).unwrap();
        c.assert_joined(&old);
        // Joined once: where the user moves it later, it stays.
        let chosen = c.store.create_session("chosen", "/w", "frag").unwrap();
        c.store.attach_segment(&segment_id(AgentKind::Claude, &nid("new")), &chosen).unwrap();
        run(&c.store, &c.paths, &Config::default(), true).unwrap();
        assert_eq!((c.of("old"), c.of("new")), (old, chosen));
    }

    #[test]
    fn a_continued_session_that_runs_keeps_its_id() {
        let c = Continued::new();
        c.start("new");
        let new = c.of("new");
        c.leave();
        c.assert_joined(&new);

        let c = Continued::new();
        c.start("old");
        c.start("new");
        c.leave();
        assert_eq!(c.sessions().len(), 2);
        // The next scan tries again, also when no file changed.
        c.store.conn.execute("DELETE FROM starts WHERE id='new'", []).unwrap();
        let old = c.of("old");
        c.scan();
        c.assert_joined(&old);
    }

    /// Opening a session reads only its own files and new ones.
    #[test]
    fn reading_one_session_finds_where_it_goes_on() {
        let later = || Instant::now() + Duration::from_secs(60);
        let c = Continued::new();
        let old = c.of("old");
        c.put_leave();
        assert!(run_session(&c.store, &c.paths, &Config::default(), &old, later()).unwrap());
        c.assert_joined(&old);

        // The new file is one frag has never seen.
        let c = Continued::new();
        let old = c.of("old");
        c.store.purge_session(&c.of("new")).unwrap();
        c.store.conn.execute_batch("DELETE FROM purged_side_parents").unwrap();
        c.put_leave();
        assert!(run_session(&c.store, &c.paths, &Config::default(), &old, later()).unwrap());
        c.assert_joined(&old);

        // The new one runs and keeps its id: the old id leads there.
        let c = Continued::new();
        let (old, new) = (c.of("old"), c.of("new"));
        c.start("new");
        c.put_leave();
        assert!(run_session(&c.store, &c.paths, &Config::default(), &old, later()).unwrap());
        c.assert_joined(&new);
        assert_eq!(c.store.resolve_session(&old).unwrap(), new);
    }

    #[test]
    fn what_a_joined_session_got_since_is_read_too() {
        let c = Continued::new();
        let old = c.of("old");
        c.put_leave();
        let file = c.paths.agent_root(AgentKind::Claude).join(format!("projects/-w/{}.jsonl", nid("new")));
        writeln!(std::fs::OpenOptions::new().append(true).open(file).unwrap(), "{}", Continued::U3.replace("u4", "u5").replace("and in the background", "the newest")).unwrap();
        assert!(run_session(&c.store, &c.paths, &Config::default(), &old, Instant::now() + Duration::from_secs(60)).unwrap());
        assert_eq!(c.of("new"), old);
        let last = c.store.session_items(&old, false).unwrap().pop().unwrap();
        assert_eq!((last.turn, last.text.as_deref()), (4, Some("the newest")));
    }

    /// A server may still have the copy of a session, and only its id says so.
    #[test]
    fn a_session_a_server_may_have_keeps_its_id() {
        let c = Continued::new();
        c.start("new");
        c.store.conn.execute("INSERT INTO outbox(workspace, server, actor, url, key, want, rev) VALUES('eng', 'server', 'alice', '', ?1, 'removed', 1)", [c.of("old")]).unwrap();
        c.leave();
        assert_eq!(c.sessions().len(), 2);
        c.store.conn.execute("DELETE FROM starts", []).unwrap();
        let old = c.of("old");
        c.scan();
        c.assert_joined(&old);
    }

    #[test]
    fn a_new_file_that_cannot_be_read_is_said() {
        let c = Continued::new();
        let read = || run_session(&c.store, &c.paths, &Config::default(), &c.of("old"), Instant::now() + Duration::from_secs(60)).unwrap();
        assert!(read());
        let day = c.paths.agent_root(AgentKind::Codex).join("sessions/2026/11/27");
        std::fs::create_dir_all(&day).unwrap();
        let bad = day.join("rollout-bad.jsonl");
        std::fs::write(&bad, "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"x\"}]}}\n").unwrap();
        assert!(!read(), "it could be the newest turns");
        // One from before the session began has nothing of it.
        let old = std::time::UNIX_EPOCH + Duration::from_secs(10);
        std::fs::File::options().write(true).open(&bad).unwrap().set_modified(old).unwrap();
        assert!(read());
        // Agy writes beside its file first.
        let folder = crate::homes::transcript_folders(&c.paths, AgentKind::Agy).remove(0);
        std::fs::create_dir_all(&folder).unwrap();
        let db = folder.join(format!("{}.db", nid("agy")));
        std::fs::write(&db, "no database").unwrap();
        std::fs::File::options().write(true).open(&db).unwrap().set_modified(old).unwrap();
        assert!(read());
        std::fs::write(db.with_extension("db-wal"), "new").unwrap();
        assert!(!read());
    }

    /// The result of a call that was still open when the session moved stands only in the new file.
    #[test]
    fn a_result_in_the_new_file_belongs_to_the_call_in_the_old_one() {
        let failed = R1.replace("\"out\"", "\"no such file\"").replace("false", "true");
        let second = U2.replace("STATUSLINE ping", "second");
        for early in [true, false] {
            let c = Continued::new();
            let old = c.of("old");
            c.store.conn.execute_batch("DELETE FROM segments; DELETE FROM sessions; DELETE FROM ingest_state; DELETE FROM purged_side_parents").unwrap();
            c.write("old", &[U1, A1]);
            let new = if early { vec![A1, &failed, &second] } else { vec![A1, &second] };
            c.write("new", &new);
            c.scan();
            let old = if c.sessions().contains(&old) { old } else { c.of("old") };
            c.leave();
            assert_eq!(c.sessions(), std::slice::from_ref(&old));
            if !early {
                let file = c.paths.agent_root(AgentKind::Claude).join(format!("projects/-w/{}.jsonl", nid("new")));
                writeln!(std::fs::OpenOptions::new().append(true).open(file).unwrap(), "{failed}").unwrap();
                c.scan();
            }
            let call = || {
                let items = c.store.session_items(&old, true).unwrap();
                let calls: Vec<_> = items.iter().filter(|i| i.kind == ItemKind::Tool).map(|i| (i.tool_output.clone(), i.tool_error)).collect();
                let size: i64 = c.store.conn.query_row("SELECT io_chars FROM segments WHERE native_id=?1", [nid("old")], |r| r.get(0)).unwrap();
                (calls, size)
            };
            let expected = (vec![(Some("no such file".to_string()), Some(true))], (r#"{"command":"ls"}"#.len() + "no such file".len()) as i64);
            assert_eq!(call(), expected, "early: {early}");
            run(&c.store, &c.paths, &Config::default(), true).unwrap();
            assert_eq!(call(), expected, "early: {early}");
        }
    }

    /// A Codex rollout of messages, each with its ordinal or, as older ones, without.
    struct Rollout {
        dir: tempfile::TempDir,
        file: PathBuf,
        store: Store,
        ordinals: bool,
    }

    impl Rollout {
        const ID: &str = "01a23683-9665-7993-8416-c6c3be934024";

        fn new(ordinals: bool, texts: &[&str]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join(format!("rollout-2026-12-02T12-28-43-{}.jsonl", Self::ID));
            let store = Store::open_in_memory().unwrap();
            store.set_index_since(0).unwrap();
            let r = Rollout { dir, file, store, ordinals };
            std::fs::write(&r.file, r.lines(texts)).unwrap();
            r.read(1);
            assert_eq!(r.texts(), texts);
            r
        }

        fn line(&self, n: usize, text: &str) -> String {
            let ordinal = if self.ordinals { format!(r#""ordinal":{n},"#) } else { String::new() };
            format!(r#"{{"timestamp":"2026-12-02T11:30:{n:02}.000Z",{ordinal}"type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"{text}"}}]}}}}"#) + "\n"
        }

        fn lines(&self, texts: &[&str]) -> String {
            texts.iter().enumerate().map(|(n, text)| self.line(n, text)).collect()
        }

        /// Writes the file in place; each time is another second.
        fn rewrite(&self, text: &str, at: u64) {
            std::fs::write(&self.file, text).unwrap();
            self.read(at);
        }

        fn read(&self, at: u64) {
            std::fs::File::options().write(true).open(&self.file).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000 + at)).unwrap();
            ingest_file(&self.store, &CodexAdapter::new(self.dir.path().into()), &self.file).unwrap();
        }

        fn texts(&self) -> Vec<String> {
            self.store.segment_user_texts(&segment_id(AgentKind::Codex, Self::ID), 100).unwrap()
        }
    }

    #[test]
    fn a_rewritten_rollout_replaces_what_was_read() {
        for ordinals in [true, false] {
            // Of the same length, in place.
            let r = Rollout::new(ordinals, &["first", "alpha", "third"]);
            r.rewrite(&r.lines(&["first", "bravo", "third"]), 2);
            assert_eq!(r.texts(), ["first", "bravo", "third"], "ordinals: {ordinals}");
            // Longer, so that the place where frag stopped is in the middle of a line.
            r.rewrite(&r.lines(&["first", "a much longer text", "third", "fourth"]), 3);
            assert_eq!(r.texts(), ["first", "a much longer text", "third", "fourth"], "ordinals: {ordinals}");
            // Rewritten by a version of frag that did not see it: a full read puts it right.
            r.store.conn.execute("UPDATE items SET text='old' WHERE text='third'", []).unwrap();
            r.store.clear_ingest_state().unwrap();
            r.read(4);
            assert_eq!(r.texts(), ["first", "a much longer text", "third", "fourth"], "ordinals: {ordinals}");
        }
        // Cut, and then it went on with the same ordinals.
        let r = Rollout::new(true, &["first", "second", "third"]);
        r.rewrite(&r.lines(&["first"]), 2);
        assert_eq!(r.texts(), ["first", "second", "third"], "what is only gone from the file stays");
        r.rewrite(&r.lines(&["first", "other"]), 3);
        assert_eq!(r.texts(), ["first", "other"]);
        // It may go on with records that are no messages, so that none has the place of an old one.
        for ordinals in [true, false] {
            let r = Rollout::new(ordinals, &["first", "second", "third"]);
            r.rewrite(&r.lines(&["first"]), 2);
            let context = |n: usize| r.line(n, "").replace("response_item", "turn_context");
            r.rewrite(&[r.line(0, "first"), context(1), context(2), r.line(3, "other")].concat(), 3);
            assert_eq!(r.texts(), ["first", "other"], "ordinals: {ordinals}");
        }
    }

    #[test]
    fn a_damaged_rollout_removes_nothing() {
        let r = Rollout::new(true, &["first", "second", "third"]);
        let good = r.lines(&["first", "second", "third"]);
        for (at, damaged) in [good.replace("\"second\"", "\"second"), good.replace("second", "other").replace("\"third\"", "\"third"), good.replace("second", "other").trim_end()[..good.len() - 9].to_string(), String::new()].iter().enumerate() {
            r.rewrite(damaged, 10 + at as u64);
            assert_eq!(r.texts(), ["first", "second", "third"], "{damaged}");
        }
        // The next good one counts.
        r.rewrite(&good.replace("second", "other"), 20);
        assert_eq!(r.texts(), ["first", "other", "third"]);
    }

    #[test]
    fn a_damaged_agy_step_removes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{}.db", nid("agy")));
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE steps(idx INT, step_type INT, status INT, step_format INT, metadata BLOB, step_payload BLOB);
            INSERT INTO steps VALUES (1, 15, 3, 0, NULL, x'a201040a026869'), (2, 15, 3, 0, NULL, x'a201040a026f6b');").unwrap();
        let store = Store::open_in_memory().unwrap();
        store.set_index_since(0).unwrap();
        let adapter = adapters::agy::AgyAdapter::new(dir.path().into());
        let read = |n: u64| {
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000 + n)).unwrap();
            ingest_file(&store, &adapter, &path).unwrap();
            let mut query = store.conn.prepare("SELECT text FROM items ORDER BY ord").unwrap();
            query.query_map([], |r| r.get::<_, String>(0)).unwrap().map(Result::unwrap).collect::<Vec<_>>()
        };
        assert_eq!(read(1), ["hi", "ok"]);
        // Cut short, a length past the end inside, no UTF-8.
        for (n, payload) in ["a201040a", "a201040a096869", "a201040a02ff69"].iter().enumerate() {
            db.execute_batch(&format!("UPDATE steps SET step_payload=x'{payload}' WHERE idx=1")).unwrap();
            assert_eq!(read(2 + n as u64), ["hi", "ok"], "{payload}");
        }
        // What comes after it is still read.
        db.execute_batch("INSERT INTO steps VALUES (3, 15, 3, 0, NULL, x'a201040a026e6f')").unwrap();
        assert_eq!(read(6), ["hi", "ok", "no"]);
        // A step without a text is no damage, and a rewind removes.
        db.execute_batch("UPDATE steps SET step_payload=x'a201040a026869' WHERE idx=1; UPDATE steps SET step_payload=x'0801' WHERE idx=2; DELETE FROM steps WHERE idx=3").unwrap();
        assert_eq!(read(7), ["hi"]);
    }

    #[test]
    fn a_continuation_is_not_joined_into_what_is_shared_or_put_away() {
        for change in ["share_mode='live', workspace='eng'", "status='trashed'"] {
            for name in ["old", "new"] {
                let c = Continued::new();
                c.store.conn.execute(&format!("UPDATE sessions SET {change} WHERE id=?1"), [c.of(name)]).unwrap();
                c.leave();
                assert_ne!(c.of("old"), c.of("new"), "{change} {name}");
            }
        }
    }

    #[test]
    fn extra_noise_and_reingest_idempotent() {
        let d = tempfile::tempdir().unwrap();
        let proj = d.path().join("projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        let f = proj.join(format!("{}.jsonl", nid("sid2")));
        std::fs::write(&f, format!("{U1}\n{U2}\n")).unwrap();
        let store = Store::open_in_memory().unwrap();
        store.set_index_since(0).unwrap();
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
        let sid = store.ensure_session_for_segment(&segment_id(AgentKind::Claude, &nid("sid2"))).unwrap();
        assert_eq!(store.session_items(&sid, false).unwrap().len(), 2);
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
        store.set_index_since(0).unwrap();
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
        let proj = paths.agent_root(AgentKind::Claude).join("projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join(format!("{}.jsonl", nid("c1"))), format!("{U1}\n{A1}\n")).unwrap();
        let day = paths.agent_root(AgentKind::Codex).join("sessions/2026/11/27");
        std::fs::create_dir_all(&day).unwrap();
        let meta = r#"{"timestamp":"2026-11-27T10:00:00.000Z","ordinal":0,"type":"session_meta","payload":{"id":"x","cwd":"/cx","source":"cli"}}"#;
        let msg = r#"{"timestamp":"2026-11-27T10:00:01.000Z","ordinal":1,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"codex hello"}]}}"#;
        std::fs::write(day.join("rollout-2026-11-27T10-00-00-01a1f4d8-109c-7973-9e6f-a2409f8b6982.jsonl"), format!("{meta}\n{msg}\n")).unwrap();
        let sub = r#"{"timestamp":"2026-11-27T10:00:00.000Z","ordinal":0,"type":"session_meta","payload":{"id":"y","cwd":"/cx","source":{"subagent":{}}}}"#;
        std::fs::write(day.join("rollout-2026-11-27T10-00-00-01a1f4d8-109c-7973-9e6f-a2409f8b6983.jsonl"), format!("{sub}\n")).unwrap();
        // A rollout without a UUID in its name and no meta id -> per-file error only.
        std::fs::write(day.join("rollout-bad.jsonl"), "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"x\"}]}}\n").unwrap();

        let store = Store::open_in_memory().unwrap();
        store.set_index_since(0).unwrap();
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
        let _ = CodexAdapter::new(paths.agent_root(AgentKind::Codex).to_path_buf());
    }

    #[test]
    fn noise_sessions_are_hidden() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        let proj = paths.agent_root(AgentKind::Claude).join("projects/-w");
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
        let day = paths.agent_root(AgentKind::Codex).join("sessions/2026/11/27");
        std::fs::create_dir_all(&day).unwrap();
        let meta = r#"{"timestamp":"2026-11-27T10:00:00.000Z","ordinal":0,"type":"session_meta","payload":{"id":"x","cwd":"/cx","source":"exec"}}"#;
        let msg = r#"{"timestamp":"2026-11-27T10:00:01.000Z","ordinal":1,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"kolko je 6 krat 7"}]}}"#;
        std::fs::write(day.join("rollout-2026-11-27T10-00-00-01a1f4d8-109c-7973-9e6f-a2409f8b6982.jsonl"), format!("{meta}\n{msg}\n")).unwrap();

        let store = Store::open_in_memory().unwrap();
        store.set_index_since(0).unwrap();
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

        // Reopening shows a hidden session for good.
        store.set_keep(&sid(&format!("claude:{}", nid("short")))).unwrap();
        run(&store, &paths, &cfg, true).unwrap();
        assert_eq!(reason(&format!("claude:{}", nid("short"))), None);
        assert_eq!(reason(&format!("claude:{}", nid("cap"))).as_deref(), Some("one-shot"));
        assert_eq!(store.list_sessions(&Default::default()).unwrap().len(), 6);
    }

    #[test]
    fn a_copilot_session_is_listed_found_and_handed_over() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        let event = |n: u32, ty: &str, data: serde_json::Value| {
            serde_json::json!({"type": ty, "data": data, "id": format!("e{n}"), "timestamp": format!("2026-12-01T10:00:{n:02}.000Z")}).to_string() + "\n"
        };
        let events = [
            event(1, "session.start", serde_json::json!({"context": {"cwd": "/w"}})),
            event(2, "user.message", serde_json::json!({"content": "count the pelicans"})),
            event(3, "tool.execution_start", serde_json::json!({"toolCallId": "c1", "toolName": "bash", "arguments": {"command": "cargo test"}})),
            event(4, "tool.execution_complete", serde_json::json!({"toolCallId": "c1", "success": true, "shellExecution": {"exitCode": 101},
                "result": {"content": "two pelicans short\n<shellId: 0 completed with exit code 101>"}})),
            event(5, "tool.execution_start", serde_json::json!({"toolCallId": "c2", "toolName": "create", "arguments": {"path": "/w/flock.rs"}})),
            event(6, "tool.execution_complete", serde_json::json!({"toolCallId": "c2", "success": true, "result": {"content": "created"}})),
            event(7, "assistant.message", serde_json::json!({"content": "There are three pelicans."})),
        ].concat();
        // The second one is a role of a crew.
        let (own, role) = (nid("own"), nid("role"));
        for id in [&own, &role] {
            let folder = adapters::copilot::sessions(paths.agent_root(AgentKind::Copilot)).join(id);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("events.jsonl"), &events).unwrap();
        }
        let store = Store::open_in_memory().unwrap();
        store.set_index_since(0).unwrap();
        store.conn.execute("INSERT INTO crew_native_sessions VALUES ('copilot', ?1, 'crew', 'executor')", [&role]).unwrap();
        run(&store, &paths, &Config::default(), false).unwrap();

        let listed = store.list_sessions(&Default::default()).unwrap();
        assert_eq!(listed.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["count the pelicans"]);
        assert_eq!(store.search("pelicans", None, 10, false).unwrap().len(), 2);
        assert!(store.segment(&segment_id(AgentKind::Copilot, &role)).unwrap().is_none());

        // A new name does not touch the transcript.
        let about = adapters::copilot::sessions(paths.agent_root(AgentKind::Copilot)).join(&own).join("workspace.yaml");
        std::fs::write(&about, "name: Pelican census\nuser_named: true\n").unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options().append(true).open(&about).unwrap().set_times(std::fs::FileTimes::new().set_modified(later)).unwrap();
        run(&store, &paths, &Config::default(), false).unwrap();
        assert_eq!(store.list_sessions(&Default::default()).unwrap()[0].title, "Pelican census");

        let sid = store.segment(&segment_id(AgentKind::Copilot, &own)).unwrap().unwrap().session_id.unwrap();
        store.conn.execute("INSERT INTO agent_links(link, session_id, agent, created_at) VALUES('9c1e44d0', ?1, 'codex', 0)", [&sid]).unwrap();
        let text = crate::handoff::build(&store, "9c1e44d0", &crate::memory::privacy::Scrubber::new(&[]), crate::handoff::BUDGET).unwrap().text;
        for part in ["Agents: copilot t1", "count the pelicans", "There are three pelicans.", "`cargo test`, exit 101", "two pelicans short", "- flock.rs (t1)", "[t1#1 bash !] cargo test", "[t1#2 create] /w/flock.rs"] {
            assert!(text.contains(part), "{part}\n{text}");
        }
    }
}
