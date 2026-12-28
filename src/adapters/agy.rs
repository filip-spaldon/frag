//! Antigravity CLI 1.5 conversation databases. Read completed chat steps from SQLite.

pub(crate) mod catalog;

use super::{Adapter, valid_native_id};
use crate::model::{AgentKind, ItemKind, ParseOutput, ParsedItem};
use crate::noise;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

pub struct AgyAdapter {
    root: PathBuf,
}

pub fn conversations(root: &Path) -> PathBuf {
    root.join("antigravity-cli/conversations")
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

/// How the conversation came to be, from its own metadata.
struct Start {
    /// `agy -p` (field 25 is 2; 1 is a window or ACP).
    print: bool,
    /// Another conversation started it (field 17, the depth below that one).
    subagent: bool,
}

fn start(db: &Connection) -> Option<Start> {
    let data: Vec<u8> = db.query_row("SELECT data FROM trajectory_metadata_blob LIMIT 1", [], |r| r.get(0)).ok()?;
    Some(Start { print: number(&data, 25) == Some(2), subagent: number(&data, 17).is_some_and(|depth| depth > 0) })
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

/// Nothing outside the file itself: no WAL or rollback journal with something in it.
fn whole(path: &Path) -> bool {
    ["db-wal", "db-journal"].iter().all(|side| !fs::metadata(path.with_extension(side)).is_ok_and(|m| m.len() > 0))
}

/// `alone`: SQLite takes the file as one that nobody writes. Else even a reader makes `-wal` and
/// `-shm` beside a WAL database, in the agent's own folder and with the time of the visit.
fn readonly(path: &Path, alone: bool) -> Result<Connection> {
    let uri = path.to_str().filter(|_| alone).map(|p| format!("file:{}?immutable=1", crate::workspace::pct_encode(p)));
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
    let db = match uri {
        Some(uri) => Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI),
        None => Connection::open_with_flags(path, flags),
    }.with_context(|| format!("opening Antigravity conversation {}", path.display()))?;
    db.busy_timeout(std::time::Duration::from_millis(250))?;
    Ok(db)
}

impl AgyAdapter {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn summary(&self, native_id: &str) -> Option<Value> {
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
        let stamp = || fs::metadata(path).and_then(|m| Ok((m.len(), m.modified()?))).ok();
        let (alone, before) = (whole(path), stamp());
        let read = self.read(path, from, alone);
        if alone && (!whole(path) || stamp() != before) {
            // Agy wrote meanwhile, and nothing kept the two apart.
            return Ok(ParseOutput { retry: true, ..Default::default() });
        }
        read
    }

}

impl AgyAdapter {
    fn read(&self, path: &Path, from: u64, alone: bool) -> Result<ParseOutput> {
        let db = readonly(path, alone)?;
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
        if let Some(start) = start(&db) {
            out.meta.is_subagent |= start.subagent;
            out.meta.source = start.print.then(|| "print".into());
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
        let summary_cwd = out.meta.cwd.clone();
        let mut first_user_step = true;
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
            let ts = timestamp(metadata);
            if let Some(ts) = ts {
                out.meta.started_at.get_or_insert(ts);
                out.meta.last_activity_at = Some(out.meta.last_activity_at.unwrap_or(ts).max(ts));
            }
            let user = step_type == 14;
            if !whole_step(payload, user) {
                out.unknown_records += 1;
                out.broken = true;
            }
            let text = if user {
                let step = field(payload, 19).unwrap_or_default();
                let step_cwd = || field(step, 12)
                    .and_then(|p| field(p, 12))
                    .and_then(|p| std::str::from_utf8(p).ok())
                    .and_then(file_uri);
                if first_user_step {
                    first_user_step = false;
                    if from == 0 {
                        out.meta.start_cwd = step_cwd().or_else(|| summary_cwd.clone());
                    }
                }
                if out.meta.cwd.is_none() {
                    out.meta.cwd = step_cwd();
                }
                user_text(step).map(|text| if noise::only_crew_notes(&text) { text } else { noise::user_text(&text) })
            } else {
                field(payload, 20)
                    .and_then(|p| field(p, 1))
                    .and_then(|p| std::str::from_utf8(p).ok())
                    .map(str::to_string)
            };
            let Some(text) = text.filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            let kind = if user && (text.starts_with("This is a continuation of frag session ") || noise::only_crew_notes(&text)) {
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
        // A conversation without user steps yet still carries its summary workspace.
        if from == 0 && first_user_step && out.meta.start_cwd.is_none() {
            out.meta.start_cwd = summary_cwd;
        }
        if out.meta.title.is_none() {
            out.meta.title = crate::curation::title_source(&out.items)
                .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
                .map(|line| line.trim().chars().take(100).collect());
        }
        Ok(out)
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

/// Until `visit` has what it wants. False when the bytes are no whole message.
fn fields<'a>(mut bytes: &'a [u8], mut visit: impl FnMut(u64, Option<&'a [u8]>, u64) -> bool) -> bool {
    while !bytes.is_empty() {
        let Some(tag) = varint(&mut bytes).filter(|tag| tag >> 3 > 0) else {
            return false;
        };
        let len = match tag & 7 {
            0 => {
                let Some(value) = varint(&mut bytes) else {
                    return false;
                };
                if visit(tag >> 3, None, value) {
                    return true;
                }
                continue;
            }
            1 => 8,
            2 => {
                let Some(len) = varint(&mut bytes).and_then(|n| usize::try_from(n).ok()) else {
                    return false;
                };
                len
            }
            5 => 4,
            _ => return false,
        };
        let Some((value, rest)) = bytes.split_at_checked(len) else {
            return false;
        };
        bytes = rest;
        if tag & 7 == 2 && visit(tag >> 3, Some(value), 0) {
            return true;
        }
    }
    true
}

/// Whether the text of a step can be read, also when it has none.
fn whole_step(payload: &[u8], user: bool) -> bool {
    let whole = |bytes: &[u8]| fields(bytes, |_, _, _| false);
    let text = |bytes: &[u8]| whole(bytes) && field(bytes, 1).is_none_or(|text| std::str::from_utf8(text).is_ok());
    let step = field(payload, if user { 19 } else { 20 }).unwrap_or_default();
    let mut parts = true;
    whole(payload) && if user {
        fields(step, |tag, data, _| {
            parts &= tag != 3 || data.is_none_or(text);
            false
        }) && parts
    } else {
        text(step)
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

pub(crate) fn role_command(command: &mut std::process::Command) {
    // ACP loads native customizations even when the flag to omit them is set.
    command.args(["acp", "--disable-telemetry"]);
}

/// `permissions.allow` of the user's settings, without the rules of `frag setup`.
pub(super) fn own_allow_rules(root: &Path) -> Vec<String> {
    let file = root.join("antigravity-cli/settings.json");
    let Ok(text) = std::fs::read(&file) else { return Vec::new() };
    let Ok(settings) = serde_json::from_slice::<Value>(&text) else { return vec![super::unreadable_rule(&file)] };
    let own = |rule: &&str| !crate::setup::READ_TOOLS.iter().any(|tool| **rule == format!("mcp(frag/{tool})"));
    settings["permissions"]["allow"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(own)
        .map(str::to_owned).collect()
}

/// The settings of a role's session. In `default` Agy asks before every action, so frag decides. The driver changes
/// the mode to Agy's `auto` where the crew is in `auto` and the role may change something.
pub(crate) fn acp_options<'a>(model: &'a str, effort: &'a str) -> Vec<(&'static str, &'a str)> {
    let (model, variant) = catalog::split_variant(model).unwrap_or((model, ""));
    let effort = if effort.is_empty() { variant } else { effort };
    let mut options = Vec::new();
    if !model.is_empty() { options.push(("model", model)); }
    if !effort.is_empty() && !model.starts_with("gemini-pro-orchestrator") {
        options.push(("thought_level", effort));
    }
    options.push(("mode", "default"));
    options
}

#[cfg(test)]
mod tests {
    use super::*;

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

        drop(db);
        let adapter = AgyAdapter::new(dir.path().into());
        let output = adapter.parse(&db_path, 0).unwrap();
        assert_eq!(output.meta.cwd.as_deref(), Some("/tmp/frag test"));
        assert_eq!(output.meta.start_cwd.as_deref(), Some("/tmp/frag test"));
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

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    #[test]
    fn reading_leaves_nothing_beside_the_conversation() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("50% of a?b#c");
        fs::create_dir(&dir).unwrap();
        let name = "e2223761-ef31-45c1-bc66-4b018b633211.db";
        let path = dir.join(name);
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE steps(idx INT, step_type INT, status INT, step_format INT, metadata BLOB, step_payload BLOB);
            INSERT INTO steps VALUES (1, 15, 3, 0, NULL, x'a201040a026869');").unwrap();
        let adapter = AgyAdapter::new(dir.clone());
        // Agy still has it open: its WAL holds the step.
        assert_eq!(adapter.parse(&path, 0).unwrap().items.len(), 1);
        drop(db);
        assert_eq!(names(&dir), [name]);
        assert_eq!(adapter.parse(&path, 0).unwrap().items.len(), 1);
        assert_eq!(names(&dir), [name]);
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
        db.execute("DELETE FROM steps WHERE step_type=101", []).unwrap();
        db.execute("DELETE FROM trajectory_meta", []).unwrap();
        assert!(AgyAdapter::new(dir.path().into()).parse(&path, 0).unwrap().retry);
    }

    #[test]
    fn a_conversation_tells_how_it_was_started() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("e2223761-ef31-45c1-bc66-4b018b633233.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE steps(idx INT, step_type INT, status INT, step_format INT, metadata BLOB, step_payload BLOB);
            CREATE TABLE trajectory_metadata_blob(id TEXT, data BLOB);").unwrap();
        db.execute("INSERT INTO trajectory_metadata_blob VALUES ('main', x'')", []).unwrap();
        // Field 25 (how) and field 17 (depth) as varints, after the folder.
        for (tail, source, subagent) in [
            (&[0xc8, 1, 1][..], None, false), (&[0xc8, 1, 2], Some("print"), false), (&[0x88, 1, 1, 0xc8, 1, 1], None, true), (&[], None, false),
        ] {
            let mut data = message(7, b"file:///app");
            data.extend(tail);
            db.execute("UPDATE trajectory_metadata_blob SET data=?1", [data]).unwrap();
            let meta = AgyAdapter::new(dir.path().into()).parse(&path, 0).unwrap().meta;
            assert_eq!((meta.source.as_deref(), meta.is_subagent), (source, subagent), "{tail:?}");
        }
    }

    #[test]
    fn start_cwd_falls_back_to_workspace_uri_when_step_one_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let id = "e2223761-ef31-45c1-bc66-4b018b633222";
        let convs = dir.path().join("antigravity-cli/conversations");
        let cache = dir.path().join("antigravity-cli/cache");
        std::fs::create_dir_all(&convs).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        let db_path = convs.join(format!("{id}.db"));
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE steps(idx INT, step_type INT, status INT, step_format INT, metadata BLOB, step_payload BLOB);").unwrap();
        let meta = message(1, &[8, 24, 16, 10]);
        // Step 1: no per-step URI. Step 2: carries bound folder /app.
        let step1 = message(19, &message(3, &message(1, b"Started in personal folder")));
        let mut step2 = message(3, &message(1, b"Switched to bound folder"));
        step2.extend(message(12, &message(12, b"file:///app")));
        db.execute("INSERT INTO steps VALUES (1, 14, 3, 0, ?1, ?2)", (&meta, step1)).unwrap();
        db.execute("INSERT INTO steps VALUES (2, 14, 3, 0, ?1, ?2)", (&meta, message(19, &step2))).unwrap();
        drop(db);

        std::fs::write(
            cache.join("conversation_metadata.json"),
            serde_json::json!({ "conversations": { id: { "summary": { "Title": "Mine", "WorkspaceURIs": ["file:///mine"] } } } }).to_string(),
        ).unwrap();

        let adapter = AgyAdapter::new(dir.path().into());
        let output = adapter.parse(&db_path, 0).unwrap();
        assert_eq!(output.meta.start_cwd.as_deref(), Some("/mine"));
    }

}
