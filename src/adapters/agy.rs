//! Antigravity CLI 1.5 conversation databases. Read completed chat steps from SQLite.
//! Frag creates a separate native database for each transfer.

pub(crate) mod catalog;
mod native;

use super::{Adapter, LaunchRequest, ModelInfo, NativeWrite, valid_native_id};
use crate::config::AgentCfg;
use crate::model::{AgentKind, ItemKind, ParseOutput, ParsedItem, TransferDoc};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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
        .env_remove("FRAG_AGY_SEED")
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
            && adapter
                .parse(&path, 0)
                .is_ok_and(|parsed| !parsed.items.is_empty() && !parsed.meta.is_subagent)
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
        let mut query = db.prepare(
            "SELECT idx, step_type, metadata, step_payload FROM steps
             WHERE status = 3 AND step_format = 0 AND step_type IN (14, 15) ORDER BY idx",
        )?;
        let mut rows = query.query([])?;
        let mut imported_count = 0;
        while let Some(row) = rows.next()? {
            let idx: i64 = row.get(0)?;
            let step_type: i64 = row.get(1)?;
            let metadata = row.get_ref(2)?.as_blob_or_null()?.unwrap_or_default();
            let payload = row.get_ref(3)?.as_blob_or_null()?.unwrap_or_default();
            if from > 0 && native::is_imported(metadata, &id, idx) {
                imported_count += 1;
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
        out.lost_imported_history = imported_count < from;
        if out.meta.title.is_none() {
            out.meta.title = crate::curation::title_source(&out.items)
                .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
                .map(|line| line.trim().chars().take(100).collect());
        }
        Ok(out)
    }

    fn context_window(&self, model: &str, cfg: &AgentCfg) -> u64 {
        cfg.context_windows.get(model).copied().unwrap_or(200_000)
    }

    fn models(&self, cfg: &AgentCfg) -> Vec<ModelInfo> {
        catalog::models(&self.root, cfg)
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
        if let Some(prompt) = &req.initial_prompt {
            let flag = if req.print {
                "--print"
            } else {
                "--prompt-interactive"
            };
            cmd.arg(format!("{flag}={prompt}"));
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

    fn write_native(&self, doc: &TransferDoc) -> Result<NativeWrite> {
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
            print: false,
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
                "--prompt-interactive=Continue",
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
