//! Antigravity CLI 1.5 conversation databases. Read completed chat steps from SQLite.
//! Frag creates a separate native database when opening shared workspace history.

pub(crate) mod catalog;
mod native;

use super::{Adapter, LaunchRequest, NativeWrite, valid_native_id};
use crate::config::AgentCfg;
use crate::model::{AgentKind, ItemKind, ParseOutput, ParsedItem, NativeDoc};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What the driver sends to `agy acp` for a crew role.
#[derive(Clone, Debug, PartialEq)]
pub struct AcpSetup {
    pub cwd: PathBuf,
    /// `mcpServers` of `session/new`.
    pub mcp_servers: Value,
    /// `session/set_config_option` pairs (config id, value): `model`, `thought_level`, `mode`.
    pub options: Vec<(&'static str, String)>,
    /// Instructions sent before the first prompt.
    pub preamble: String,
}

pub(crate) fn acp_model_options(model: &str, effort: &str) -> Vec<(&'static str, String)> {
    // ACP exposes base model IDs and a separate thought_level selector, even when the
    // CLI catalog lists variants such as gemini-4-hydrogen-low.
    let model = catalog::split_variant(model).map_or(model, |(base, _)| base);
    let mut options = vec![("model", model.to_owned())];
    if !model.starts_with("gemini-pro-orchestrator") {
        options.push(("thought_level", effort.to_owned()));
    }
    options
}

pub struct AgyAdapter {
    root: PathBuf,
}

pub fn conversations(root: &Path) -> PathBuf {
    root.join("antigravity-cli/conversations")
}

/// Antigravity's interactive CLI resolves its profile relative to its process home.
/// Keep the override on this child only, including for passthrough and login.
pub fn command(binary: &str, home: &Path) -> Command {
    let mut cmd = Command::new(binary);
    cmd.env("HOME", home)
        .env_remove("ANTIGRAVITY_GEMINI_DIR")
        .env_remove("ANTIGRAVITY_APP_DATA_DIR")
        .env_remove("ANTIGRAVITY_EXECUTABLE_DATA_DIR");
    cmd
}

/// The CLI emits this event once it creates a conversation in its local backend.
pub fn created_conversation(log: &Path, root: &Path) -> Result<Option<(String, PathBuf)>> {
    use std::io::{BufRead, BufReader};
    let file = fs::File::open(log)?;
    let adapter = AgyAdapter::new(root.to_owned());
    for line in BufReader::new(file).lines() {
        let line = line?;
        let Some((_, rest)) = line.split_once("] Created conversation ") else {
            continue;
        };
        let Some(id) = rest
            .split_whitespace()
            .next()
            .filter(|id| valid_native_id(id))
        else {
            continue;
        };
        let path = conversations(root).join(format!("{id}.db"));
        if path.is_file()
            && adapter.parse(&path, 0).is_ok_and(|parsed| {
                !parsed.items.is_empty()
                    && !parsed.meta.is_subagent
                    && parsed.meta.side_of.is_none()
            })
        {
            return Ok(Some((id.to_string(), path)));
        }
    }
    Ok(None)
}

/// Last model selected inside an Agy session, read from its per-launch `--log-file`.
/// Agy logs `Propagating selected model override to backend: label="..."` both at startup
/// and whenever the user switches models with `/model`.
pub fn selected_model(log: &Path, root: &Path) -> Option<(String, Option<String>)> {
    use std::io::{BufRead, BufReader};
    let file = fs::File::open(log).ok()?;
    let mut last_label: Option<String> = None;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Some((_, rest)) = line.split_once("Propagating selected model override to backend: label=\"") else {
            continue;
        };
        let Some((label, _)) = rest.split_once('"') else {
            continue;
        };
        if !label.is_empty() {
            last_label = Some(label.to_string());
        }
    }
    catalog::id_for_label(root, &last_label?)
}

/// `trajectory_meta.trajectory_type` of a `/btw` side question (a normal conversation has 4).
const SIDE_TRAJECTORY: i64 = 22;

/// A `/btw` side question: its own conversation database that starts with a copy of the parent
/// conversation's steps, then a boundary step, then the side question and its answer.
struct SideConversation {
    /// The conversation it was asked in (`parent_references` field 6).
    parent: Option<String>,
    /// The last step that is not the side thread's own: the boundary step (type 101 with
    /// `side_question_boundary` in field 114.3), else the last copied parent step
    /// (`parent_references` field 2).
    boundary: Option<i64>,
}

fn trajectory_type(db: &Connection, id: &str) -> Option<i64> {
    db.query_row(
        "SELECT trajectory_type FROM trajectory_meta WHERE cascade_id = ?1",
        [id],
        |r| r.get(0),
    )
    .ok()
}

fn side_conversation(db: &Connection, id: &str) -> Option<SideConversation> {
    let kind = trajectory_type(db, id);
    let mut boundary = None;
    if let Ok(mut query) =
        db.prepare("SELECT idx, step_payload FROM steps WHERE step_type = 101 ORDER BY idx")
        && let Ok(mut rows) = query.query([])
    {
        while let Ok(Some(row)) = rows.next() {
            let payload = row
                .get_ref(1)
                .ok()
                .and_then(|v| v.as_blob_or_null().ok().flatten())
                .unwrap_or_default();
            let mark = field(payload, 114).and_then(|b| field(b, 3));
            if mark == Some(b"side_question_boundary".as_slice()) {
                boundary = row.get::<_, i64>(0).ok();
                break;
            }
        }
    }
    if kind != Some(SIDE_TRAJECTORY) && boundary.is_none() {
        return None;
    }
    let reference: Option<Vec<u8>> = db
        .query_row("SELECT data FROM parent_references ORDER BY idx LIMIT 1", [], |r| r.get(0))
        .ok();
    let parent = reference
        .as_deref()
        .and_then(|d| field(d, 6))
        .and_then(|p| std::str::from_utf8(p).ok())
        .filter(|p| valid_native_id(p) && *p != id)
        .map(str::to_string);
    let copied = reference
        .as_deref()
        .and_then(|d| number(d, 2))
        .and_then(|n| i64::try_from(n).ok());
    Some(SideConversation { parent, boundary: boundary.or(copied) })
}

/// Whether a conversation database is a `/btw` side question; `None` while Agy has not written
/// its trajectory yet (or the file cannot be read).
pub fn is_side_question(path: &Path) -> Option<bool> {
    let id = path.file_stem()?.to_str()?;
    let db = readonly(path).ok()?;
    if side_conversation(&db, id).is_some() {
        return Some(true);
    }
    trajectory_type(&db, id).map(|_| false)
}

fn readonly(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening Antigravity conversation {}", path.display()))?;
    db.busy_timeout(std::time::Duration::from_millis(250))?;
    Ok(db)
}

/// Copy a closed conversation without opening the original with SQLite (which can modify
/// WAL sidecars even on a read-only connection).
pub fn copy_conversation(src: &Path, dst: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let wal = src.with_extension("db-wal");
    let state = || -> Result<_> {
        if fs::metadata(&wal).is_ok_and(|m| m.len() > 0) {
            bail!(
                "close Antigravity before copying an active conversation: {}",
                src.display()
            );
        }
        let m = fs::metadata(src)?;
        Ok((
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        ))
    };
    let before = state()?;
    let tmp = dst.with_extension(format!("{}.copy", uuid::Uuid::new_v4()));
    let mut output = super::create_private(&tmp)?;
    let result = (|| {
        std::io::copy(&mut fs::File::open(src)?, &mut output)?;
        if state()? != before {
            bail!(
                "Antigravity conversation changed during import: {}",
                src.display()
            );
        }
        output.sync_all()?;
        fs::hard_link(&tmp, dst).context("publishing Antigravity conversation")
    })();
    let _ = fs::remove_file(tmp);
    result
}

fn imported_metadata(root: &Path, native_id: &str) -> PathBuf {
    root.join(format!(
        "antigravity-cli/.frag-import-metadata/{native_id}.json"
    ))
}

impl AgyAdapter {
    /// `agy acp` with frag's Agy home as `HOME`, plus the `session/new` and
    /// `session/set_config_option` content of one crew role. Always a new session.
    pub fn headless_command(&self, req: &super::HeadlessRequest, cfg: &AgentCfg) -> Result<(Command, AcpSetup)> {
        req.validate()?;
        let home = self.root.parent().context("missing Antigravity profile home")?;
        let inj = &req.injection;
        let pairs = |m: &std::collections::BTreeMap<String, String>| -> Vec<Value> {
            m.iter().map(|(k, v)| serde_json::json!({"name": k, "value": v})).collect()
        };
        let mut servers = Vec::new();
        for (name, m) in &inj.mcp {
            if !crate::settings::valid_name(name) || m.is_sse() {
                continue;
            }
            if let Some(url) = &m.url {
                servers.push(serde_json::json!({"type": "http", "name": name, "url": url, "headers": pairs(&m.headers)}));
            } else if let Some(command) = &m.command {
                servers.push(serde_json::json!({"name": name, "command": command, "args": m.args, "env": pairs(&m.env)}));
            }
        }
        let (bin, args) = req.frag_mcp()?;
        let env: std::collections::BTreeMap<String, String> =
            req.mcp_env(AgentKind::Agy).into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        servers.push(serde_json::json!({"name": "frag", "command": bin, "args": args, "env": pairs(&env)}));
        let mut options = acp_model_options(&req.model, &req.effort);
        let grant = req.grant();
        options.push(("mode", match grant {
            super::Grant::ReadOnly => "plan",
            super::Grant::Write { ask: true } => "default",
            super::Grant::Write { ask: false } => "accept-edits",
            super::Grant::Bypass => "auto",
        }.into()));
        let mut c = command(&cfg.binary, home);
        c.args(["acp", "--disable-telemetry"]);
        if grant == super::Grant::Bypass {
            c.arg("--dangerously-skip-permissions");
        }
        req.apply_env(&mut c, AgentKind::Agy);
        let mut preamble = req.injection.instructions_text.clone().unwrap_or_default();
        if !preamble.is_empty() && !req.role_prompt.is_empty() {
            preamble.push_str("\n\n");
        }
        preamble.push_str(&req.role_prompt);
        Ok((c, AcpSetup { cwd: req.cwd.clone(), mcp_servers: servers.into(), options, preamble }))
    }

    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn summary(&self, native_id: &str) -> Option<Value> {
        let cached = || {
            let data = fs::read(
                self.root
                    .join("antigravity-cli/cache/conversation_metadata.json"),
            )
            .ok()?;
            let cache: Value = serde_json::from_slice(&data).ok()?;
            Some(
                cache
                    .get("conversations")?
                    .get(native_id)?
                    .get("summary")?
                    .clone(),
            )
        };
        cached().or_else(|| {
            let data = fs::read(imported_metadata(&self.root, native_id)).ok()?;
            serde_json::from_slice(&data).ok()
        })
    }

    pub fn save_import_metadata(root: &Path, id: &str, summary: &Value) -> Result<()> {
        use std::io::Write;
        let file = imported_metadata(root, id);
        fs::create_dir_all(file.parent().unwrap())?;
        let data = serde_json::json!({"Title": summary["Title"], "WorkspaceURIs": summary["WorkspaceURIs"]});
        match super::create_private(&file) {
            Ok(mut output) => output.write_all(&serde_json::to_vec(&data)?)?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}

impl Adapter for AgyAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Agy
    }

    fn discover(&self) -> Result<Vec<PathBuf>> {
        let dir = conversations(&self.root);
        let files = match fs::read_dir(dir) {
            Ok(files) => files,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        Ok(files
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.path())
            .filter(|p| self.native_id_from_path(p).is_some())
            .collect())
    }

    fn native_id_from_path(&self, path: &Path) -> Option<String> {
        let id = path.file_stem()?.to_str()?;
        (path.extension().is_some_and(|e| e == "db") && valid_native_id(id)).then(|| id.into())
    }

    fn parse(&self, path: &Path, from: u64) -> Result<ParseOutput> {
        let db = readonly(path)?;
        // Classify and read steps in the same SQLite snapshot.
        let db = db.unchecked_transaction()?;
        let mut out = ParseOutput::default();
        let id = self
            .native_id_from_path(path)
            .context("invalid Antigravity conversation filename")?;
        if let Some(summary) = self.summary(&id) {
            out.meta.is_subagent = summary["Internal"].as_bool() == Some(true);
            out.meta.cwd = summary["WorkspaceURIs"]
                .as_array()
                .into_iter()
                .flatten()
                .find_map(|uri| uri.as_str().and_then(file_uri));
            out.meta.title = summary["Title"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
        let unsupported: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM steps WHERE step_type IN (14, 15) AND step_format <> 0)",
            [],
            |r| r.get(0),
        )?;
        if unsupported {
            bail!("unsupported Antigravity chat format in {}", path.display());
        }
        let side = side_conversation(&db, &id);
        if side.is_none()
            && trajectory_type(&db, &id).is_none()
            && db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='trajectory_meta' AND type='table')",
                [], |r| r.get::<_, bool>(0),
            )?
        {
            // Agy can copy the parent steps before the new trajectory is classified.
            return Ok(ParseOutput { retry: true, ..Default::default() });
        }
        let mut query = db.prepare(
            "SELECT idx, step_type, metadata, step_payload FROM steps
             WHERE status = 3 AND step_format = 0 AND step_type IN (14, 15) ORDER BY idx",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let idx: i64 = row.get(0)?;
            let step_type: i64 = row.get(1)?;
            let metadata = row.get_ref(2)?.as_blob_or_null()?.unwrap_or_default();
            let payload = row.get_ref(3)?.as_blob_or_null()?.unwrap_or_default();
            if from > 0 && native::is_imported(metadata, &id, idx) {
                continue;
            }
            let ts = timestamp(metadata);
            if let Some(ts) = ts {
                out.meta.started_at.get_or_insert(ts);
                out.meta.last_activity_at = Some(out.meta.last_activity_at.unwrap_or(ts).max(ts));
            }
            let user = step_type == 14;
            let text = if user {
                let step = field(payload, 19).unwrap_or_default();
                if out.meta.cwd.is_none() {
                    out.meta.cwd = field(step, 12)
                        .and_then(|p| field(p, 12))
                        .and_then(|p| std::str::from_utf8(p).ok())
                        .and_then(file_uri);
                }
                user_text(step)
            } else {
                field(payload, 20)
                    .and_then(|p| field(p, 1))
                    .and_then(|p| std::str::from_utf8(p).ok())
                    .map(str::to_string)
            };
            let Some(text) = text.filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            let kind = if user && text.starts_with("This is a continuation of frag session ") {
                ItemKind::Injected
            } else if user {
                ItemKind::User
            } else {
                ItemKind::Assistant
            };
            out.items.push(ParsedItem {
                source_ref: idx.to_string(),
                kind,
                text: Some(text),
                tool: None,
                ts,
                starts_turn: kind == ItemKind::User,
            });
        }
        if let Some(side) = side {
            // Its questions belong to the parent conversation; the copied parent steps do not.
            let items = std::mem::take(&mut out.items);
            out.meta.title = None;
            match side.parent {
                Some(parent) => {
                    let own: Vec<ParsedItem> = items
                        .into_iter()
                        .filter(|i| {
                            let idx = i.source_ref.parse::<i64>().unwrap_or(i64::MIN);
                            side.boundary.is_some_and(|b| idx > b)
                        })
                        .collect();
                    out.side = crate::model::side_pairs(&id, &own);
                    out.meta.side_of = Some(parent);
                    out.meta.is_subagent = false;
                }
                // Without its parent it belongs nowhere; never a session of its own.
                None => out.meta.is_subagent = true,
            }
            return Ok(out);
        }
        if out.meta.title.is_none() {
            out.meta.title = crate::curation::title_source(&out.items)
                .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
                .map(|line| line.trim().chars().take(100).collect());
        }
        Ok(out)
    }

    fn launch_command(&self, req: &LaunchRequest, cfg: &AgentCfg) -> Result<Command> {
        let default_home = self
            .root
            .parent()
            .context("missing Antigravity profile home")?;
        let home = req.home_override.as_deref().unwrap_or(default_home);
        let mut cmd = command(&cfg.binary, home);
        cmd.env("FRAG_SESSION_ID", &req.frag_session);
        cmd.env("FRAG_AGENT", "agy");
        cmd.env("FRAG_CWD", &req.cwd);
        if let Some(ws) = super::active_workspace(req.workspace.as_deref()) {
            cmd.env("FRAG_WORKSPACE", ws);
        } else {
            cmd.env_remove("FRAG_WORKSPACE");
        }
        if !req.cwd.as_os_str().is_empty() {
            cmd.current_dir(&req.cwd);
        }
        if let Some(id) = &req.resume {
            if !valid_native_id(id) {
                bail!("invalid Antigravity conversation ID");
            }
            cmd.arg(format!("--conversation={id}"));
        }
        let effort = req.effort.as_deref().unwrap_or_default();
        if !effort.is_empty() && !super::valid_effort(effort) {
            bail!("invalid effort level: {effort:?}");
        }
        let raw_model = req.model.as_deref().unwrap_or_default();
        if !raw_model.is_empty() && !super::valid_model(raw_model) {
            bail!("invalid model name: {raw_model:?}");
        }
        let (model, uses_variant) = catalog::selection(&self.root, raw_model, effort);
        if !model.is_empty() {
            cmd.arg(format!("--model={model}"));
        }
        if !effort.is_empty() && !uses_variant {
            cmd.arg(format!("--effort={effort}"));
        }
        if req.print && let Some(prompt) = &req.initial_prompt {
            cmd.arg(format!("--print={prompt}"));
        }
        Ok(cmd)
    }

    fn identify_new(
        &self,
        _cwd: &Path,
        _since_ms: i64,
        _claimed: &[String],
    ) -> Result<Option<(String, PathBuf)>> {
        // New Agy sessions are identified from the dedicated log of each launched child.
        Ok(None)
    }

    fn write_native(&self, doc: &NativeDoc) -> Result<NativeWrite> {
        native::write(&self.root, doc)
    }
}

// Read only fields used by the CLI's stored CascadeStep protobuf. Unknown fields are skipped.
fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        if shift == 63 && byte > 1 {
            return None;
        }
        n |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(n);
        }
    }
    None
}

fn fields<'a>(mut bytes: &'a [u8], mut visit: impl FnMut(u64, Option<&'a [u8]>, u64) -> bool) {
    while !bytes.is_empty() {
        let Some(tag) = varint(&mut bytes) else {
            return;
        };
        let len = match tag & 7 {
            0 => {
                let Some(value) = varint(&mut bytes) else {
                    return;
                };
                if visit(tag >> 3, None, value) {
                    return;
                }
                continue;
            }
            1 => 8,
            2 => {
                let Some(len) = varint(&mut bytes).and_then(|n| usize::try_from(n).ok()) else {
                    return;
                };
                len
            }
            5 => 4,
            _ => return,
        };
        let Some((value, rest)) = bytes.split_at_checked(len) else {
            return;
        };
        bytes = rest;
        if tag & 7 == 2 && visit(tag >> 3, Some(value), 0) {
            return;
        }
    }
}

fn field(bytes: &[u8], key: u64) -> Option<&[u8]> {
    let mut found = None;
    fields(bytes, |tag, data, _| {
        found = data.filter(|_| tag == key);
        found.is_some()
    });
    found
}

/// The first varint field `key`.
fn number(bytes: &[u8], key: u64) -> Option<u64> {
    let mut found = None;
    fields(bytes, |tag, data, value| {
        if tag == key && data.is_none() {
            found = Some(value);
        }
        found.is_some()
    });
    found
}

fn user_text(step: &[u8]) -> Option<String> {
    let mut parts = Vec::new();
    fields(step, |tag, data, _| {
        if let Some(text) = data
            .filter(|_| tag == 3)
            .and_then(|part| field(part, 1))
            .and_then(|part| std::str::from_utf8(part).ok())
        {
            parts.push(text);
        }
        false
    });
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn timestamp(metadata: &[u8]) -> Option<i64> {
    let mut secs = None;
    let mut nanos = 0;
    fields(field(metadata, 1)?, |tag, _, value| {
        match tag {
            1 => secs = i64::try_from(value).ok(),
            2 => nanos = value.min(999_999_999) as i64,
            _ => {}
        }
        false
    });
    secs?.checked_mul(1000)?.checked_add(nanos / 1_000_000)
}

fn file_uri(value: &str) -> Option<String> {
    let path = value.strip_prefix("file://")?;
    if !path.starts_with('/') {
        return None;
    }
    let mut bytes = path.as_bytes().iter().copied();
    let mut result = Vec::with_capacity(path.len());
    while let Some(b) = bytes.next() {
        let b = if b == b'%' {
            let hi = char::from(bytes.next()?).to_digit(16)?;
            let lo = char::from(bytes.next()?).to_digit(16)?;
            (hi * 16 + lo) as u8
        } else {
            b
        };
        if b == 0 {
            return None;
        }
        result.push(b);
    }
    String::from_utf8(result).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::Injection;

    fn message(tag: u8, value: &[u8]) -> Vec<u8> {
        assert!(value.len() < 128);
        let mut bytes = if tag < 16 {
            vec![tag * 8 + 2]
        } else {
            vec![(tag % 16) * 8 + 130, tag / 16]
        };
        bytes.push(value.len() as u8);
        bytes.extend(value);
        bytes
    }

    #[test]
    fn reads_chat_from_a_read_only_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("e2223761-ef31-45c1-bc66-4b018b633211.db");
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE steps(idx INT, step_type INT, status INT, step_format INT, metadata BLOB, step_payload BLOB);").unwrap();
        let query = "INSERT INTO steps VALUES (?1, ?2, ?3, 0, ?4, ?5)";
        let meta = message(1, &[8, 24, 16, 10]);
        let mut user = message(3, &message(2, b"attached context"));
        user.extend(message(3, &message(1, b"Fix the test")));
        user.extend(message(12, &message(12, b"file:///tmp/frag%20test")));
        db.execute(query, (1, 14, 3, &meta, message(19, &user)))
            .unwrap();
        db.execute(
            query,
            (
                2,
                15,
                2,
                &meta,
                message(20, &message(1, b"Still streaming")),
            ),
        )
        .unwrap();
        db.execute(
            query,
            (3, 15, 3, &meta, message(20, &message(1, b"Fixed the test"))),
        )
        .unwrap();
        db.execute(query, (4, 17, 3, &meta, message(24, b"tool output")))
            .unwrap();

        let copy = dir.path().join("52a7aa6e-91a6-42db-af44-693bee7a3094.db");
        assert!(copy_conversation(&db_path, &copy).is_err());
        drop(db);
        copy_conversation(&db_path, &copy).unwrap();
        let adapter = AgyAdapter::new(dir.path().into());
        let output = adapter.parse(&copy, 0).unwrap();
        assert_eq!(output.meta.cwd.as_deref(), Some("/tmp/frag test"));
        assert_eq!(output.meta.started_at, Some(24_000));
        let chat: Vec<_> = output
            .items
            .iter()
            .map(|i| (i.kind, i.text.as_deref().unwrap()))
            .collect();
        assert_eq!(
            chat,
            [
                (ItemKind::User, "Fix the test"),
                (ItemKind::Assistant, "Fixed the test")
            ]
        );
    }

    const PARENT: &str = "91413f9b-0000-4000-8000-000000000001";
    const SIDE: &str = "a0b47fcf-0000-4000-8000-000000000002";

    /// A `/btw` side question database as Agy 1.5.27 writes it (test strings only): a copy of the
    /// parent's steps, the boundary step, then the side question and its answer.
    fn side_db(dir: &Path, boundary: bool, answered: bool) -> PathBuf {
        let path = dir.join(format!("{SIDE}.db"));
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE trajectory_meta(trajectory_id TEXT, cascade_id TEXT, trajectory_type INT, source INT);
             CREATE TABLE steps(idx INT, step_type INT, status INT, step_format INT, metadata BLOB, step_payload BLOB);
             CREATE TABLE parent_references(idx INT, data BLOB);",
        )
        .unwrap();
        db.execute("INSERT INTO trajectory_meta VALUES ('t', ?1, 22, 17)", [SIDE]).unwrap();
        let mut reference = message(1, b"parent-trajectory");
        reference.extend([0x10, 1]);
        reference.extend(message(6, PARENT.as_bytes()));
        db.execute("INSERT INTO parent_references VALUES (0, ?1)", [reference]).unwrap();
        let query = "INSERT INTO steps VALUES (?1, ?2, 3, 0, ?3, ?4)";
        let at = |secs: u8| message(1, &[8, secs, 16, 0]);
        let user = |text: &[u8]| message(19, &message(3, &message(1, text)));
        let reply = |text: &[u8]| message(20, &message(1, text));
        db.execute(query, (0, 14, at(10), user(b"parent question"))).unwrap();
        db.execute(query, (1, 15, at(11), reply(b"parent answer"))).unwrap();
        if boundary {
            let mut mark = message(1, b"Above is the conversation history from the parent conversation");
            mark.extend(message(3, b"side_question_boundary"));
            db.execute(query, (2, 101, at(20), message(114, &mark))).unwrap();
        }
        db.execute(query, (3, 14, at(21), user(b"what color is the sky? answer BLUE-SIDE"))).unwrap();
        if answered {
            db.execute(query, (4, 15, at(22), reply(b"BLUE-SIDE"))).unwrap();
        }
        path
    }

    #[test]
    fn a_btw_side_question_belongs_to_its_parent() {
        for boundary in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = side_db(dir.path(), boundary, true);
            let adapter = AgyAdapter::new(dir.path().into());
            let output = adapter.parse(&path, 0).unwrap();
            assert_eq!(output.meta.side_of.as_deref(), Some(PARENT));
            assert!(output.items.is_empty() && output.meta.title.is_none() && !output.meta.is_subagent);
            assert_eq!(
                output.side,
                [crate::model::SideQa {
                    key: format!("{SIDE}#1"),
                    asked_at: Some(21_000),
                    question: "what color is the sky? answer BLUE-SIDE".into(),
                    answer: Some("BLUE-SIDE".into()),
                }],
                "boundary step: {boundary}"
            );
            assert_eq!(is_side_question(&path), Some(true));
        }
        let dir = tempfile::tempdir().unwrap();
        let path = side_db(dir.path(), true, false);
        let output = AgyAdapter::new(dir.path().into()).parse(&path, 0).unwrap();
        assert_eq!(output.side.len(), 1);
        assert_eq!(output.side[0].answer, None);
        // Without a parent reference it belongs nowhere and is no session either.
        Connection::open(&path).unwrap().execute("DELETE FROM parent_references", []).unwrap();
        let output = AgyAdapter::new(dir.path().into()).parse(&path, 0).unwrap();
        assert!(output.meta.is_subagent && output.meta.side_of.is_none() && output.items.is_empty());
        // An ordinary conversation, and one Agy has not described yet.
        let db = Connection::open(&path).unwrap();
        db.execute("UPDATE trajectory_meta SET trajectory_type = 4", []).unwrap();
        assert_eq!(is_side_question(&path), Some(true), "the boundary identifies the copy");
        db.execute("DELETE FROM steps WHERE step_type=101", []).unwrap();
        assert_eq!(is_side_question(&path), Some(false));
        db.execute("DELETE FROM trajectory_meta", []).unwrap();
        assert_eq!(is_side_question(&path), None);
        assert!(AgyAdapter::new(dir.path().into()).parse(&path, 0).unwrap().retry);
    }

    #[test]
    fn btw_watcher_stores_side_questions_under_the_parent_only() {
        let dir = tempfile::tempdir().unwrap();
        let conv = conversations(dir.path());
        fs::create_dir_all(&conv).unwrap();
        let path = side_db(&conv, true, false);
        // The parent, an ordinary conversation.
        let parent = conv.join(format!("{PARENT}.db"));
        let db = Connection::open(&parent).unwrap();
        db.execute_batch(
            "CREATE TABLE trajectory_meta(trajectory_id TEXT, cascade_id TEXT, trajectory_type INT, source INT);
             CREATE TABLE steps(idx INT, step_type INT, status INT, step_format INT, metadata BLOB, step_payload BLOB);",
        )
        .unwrap();
        db.execute("INSERT INTO trajectory_meta VALUES ('p', ?1, 4, 17)", [PARENT]).unwrap();
        db.execute(
            "INSERT INTO steps VALUES (0, 14, 3, 0, ?1, ?2)",
            (message(1, &[8, 10, 16, 0]), message(19, &message(3, &message(1, b"parent question")))),
        )
        .unwrap();
        drop(db);
        let store = crate::store::Store::open_in_memory().unwrap();
        let adapter = AgyAdapter::new(dir.path().into());
        let mut plain = std::collections::HashSet::new();
        assert_eq!(crate::ingest::capture_agy_sides(&store, &adapter, 0, &mut plain), 1);
        assert!(plain.contains(&parent), "the parent is no side question");
        assert!(store.segment(&format!("agy:{SIDE}")).unwrap().is_none(), "a side question is never a segment");
        let n: i64 = store.conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
        // The answer arrives; the row is updated. Then Agy deletes the database.
        Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO steps VALUES (4, 15, 3, 0, ?1, ?2)",
                (message(1, &[8, 22, 16, 0]), message(20, &message(1, b"BLUE-SIDE"))),
            )
            .unwrap();
        assert_eq!(crate::ingest::capture_agy_sides(&store, &adapter, 0, &mut plain), 1);
        fs::remove_file(&path).unwrap();
        assert_eq!(crate::ingest::capture_agy_sides(&store, &adapter, 0, &mut plain), 0);
        // Once the parent is indexed, the question shows in its session after the turn it followed.
        crate::ingest::ingest_file(&store, &adapter, &parent).unwrap();
        let sid = store.segment(&format!("agy:{PARENT}")).unwrap().unwrap().session_id.unwrap();
        let rows = store.side_questions(&sid).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].id.as_str(), rows[0].answer.as_deref(), rows[0].turn), (format!("agy:{SIDE}#1").as_str(), Some("BLUE-SIDE"), 1));
        // Nothing changed since: the watcher reads nothing.
        assert_eq!(crate::ingest::capture_agy_sides(&store, &adapter, crate::model::now_ms() + 60_000, &mut plain), 0);
    }

    #[test]
    fn launches_with_an_isolated_profile_and_native_resume() {
        let adapter = AgyAdapter::new("/test/frag/env/agy/.gemini".into());
        let req = LaunchRequest {
            cwd: "/work".into(),
            model: Some("example".into()),
            effort: Some("max".into()),
            resume: Some("52a7aa6e-91a6-42db-af44-693bee7a3094".into()),
            new_native_id: None,
            frag_session: "session".into(),
            injection: Injection::default(),
            initial_prompt: Some("Continue".into()),
            print: true,
            workspace: None,
            home_override: None,
        };
        let cmd = adapter
            .launch_command(&req, &crate::config::AgentsCfg::default().agy)
            .unwrap();
        assert_eq!(cmd.get_program(), "agy");
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == "HOME" && v.is_some_and(|p| p == "/test/frag/env/agy"))
        );
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == "FRAG_AGENT" && v.is_some_and(|p| p == "agy"))
        );
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == "FRAG_CWD" && v.is_some_and(|p| p == "/work"))
        );
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                "--conversation=52a7aa6e-91a6-42db-af44-693bee7a3094",
                "--model=example",
                "--effort=max",
                "--print=Continue",
            ]
        );
    }

    #[test]
    fn reads_last_selected_model_from_per_launch_log() {
        let dir = tempfile::tempdir().unwrap();
        catalog::save(
            dir.path(),
            "gemini-4-neon-medium\tGemini 4 Neon (Medium)\nclaude-opus-5-5-high\tClaude Opus 5.5 (High)\ngemini-pro-orchestrator\tOrchestrator (Carbon)\n",
        )
        .unwrap();
        let log = dir.path().join("frag-test.log");
        fs::write(
            &log,
            "I1204 12:45:45.011713 128 model_config_manager.go:375] Propagating selected model override to backend: label=\"Gemini 4 Neon (Medium)\"\n\
             I1204 12:56:37.568956 4543 model_config_manager.go:375] Propagating selected model override to backend: label=\"Claude Opus 5.5 (High)\"\n",
        )
        .unwrap();
        assert_eq!(
            selected_model(&log, dir.path()),
            Some(("claude-opus-5-5-high".into(), Some("high".into())))
        );
        fs::write(
            &log,
            "I1204 13:01:00.000000 1 model_config_manager.go:375] Propagating selected model override to backend: label=\"Orchestrator (Carbon)\"\n",
        )
        .unwrap();
        assert_eq!(
            selected_model(&log, dir.path()),
            Some(("gemini-pro-orchestrator".into(), None))
        );
        assert_eq!(selected_model(&dir.path().join("missing.log"), dir.path()), None);
    }
}
