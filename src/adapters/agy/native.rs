//! SQLite trajectory format used by Antigravity CLI 1.5. Only text chat is synthesized.

use super::{conversations, field};
use crate::adapters::{NativeWrite, create_private};
use crate::model::{Role, TransferDoc, now_ms};
use anyhow::{Result, bail};
use rusqlite::{Connection, params};
use std::fmt::Write as _;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use uuid::Uuid;

const SCHEMA: &str = "
PRAGMA user_version=1;
CREATE TABLE trajectory_meta (trajectory_id TEXT PRIMARY KEY, cascade_id TEXT, trajectory_type INTEGER, source INTEGER);
CREATE TABLE steps (
    idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL DEFAULT 0, status INTEGER NOT NULL DEFAULT 0,
    has_subtrajectory NUMERIC NOT NULL DEFAULT false, metadata BLOB, error_details BLOB,
    permissions BLOB, task_details BLOB, render_info BLOB, step_payload BLOB,
    step_format INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB, size INTEGER NOT NULL DEFAULT 0);
CREATE TABLE executor_metadata (idx INTEGER PRIMARY KEY, data BLOB);
CREATE TABLE parent_references (idx INTEGER PRIMARY KEY, data BLOB);
CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY DEFAULT 'main', data BLOB);
CREATE TABLE battle_mode_infos (idx INTEGER PRIMARY KEY, data BLOB);
";

/// Separate identity for synthetic steps, so a rewind can reuse an index without hiding new chat.
fn step_id(conversation: &str, index: i64) -> String {
    format!("{}-f2a6-8a67-8000-{index:012x}", &conversation[..8])
}

pub(super) fn is_imported(metadata: &[u8], conversation: &str, index: i64) -> bool {
    field(metadata, 12).is_some_and(|id| id == step_id(conversation, index).as_bytes())
}

fn varint(out: &mut Vec<u8>, mut n: u64) {
    while n >= 128 {
        out.push((n as u8 & 0x7f) | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

#[derive(Default)]
struct Proto(Vec<u8>);

impl Proto {
    fn number(&mut self, field: u64, value: u64) {
        varint(&mut self.0, field << 3);
        varint(&mut self.0, value);
    }

    fn bytes(&mut self, field: u64, value: impl AsRef<[u8]>) {
        let value = value.as_ref();
        varint(&mut self.0, (field << 3) | 2);
        varint(&mut self.0, value.len() as u64);
        self.0.extend_from_slice(value);
    }
}

fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

pub(super) fn write(root: &Path, doc: &TransferDoc) -> Result<NativeWrite> {
    let cwd = Path::new(&doc.cwd);
    if !cwd.is_absolute() {
        bail!("an Antigravity transfer needs an absolute workspace path");
    }
    let dir = conversations(root);
    fs::create_dir_all(&dir)?;
    let native_id = Uuid::new_v4().to_string();
    let path = dir.join(format!("{native_id}.db"));
    let tmp = dir.join(format!("{native_id}.tmp"));
    create_private(&tmp)?;
    let result = (|| {
        populate(&tmp, doc, &native_id, &file_uri(cwd))?;
        let bytes = fs::metadata(&tmp)?.len();
        Ok(NativeWrite {
            native_id,
            path,
            bytes,
            import_offset: doc.messages.len() as u64,
            staged: Some(tmp.clone()),
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn populate(db_path: &Path, doc: &TransferDoc, conversation: &str, uri: &str) -> Result<()> {
    let mut db = Connection::open(db_path)?;
    let tx = db.transaction()?;
    tx.execute_batch(SCHEMA)?;

    let trajectory = Uuid::new_v4().to_string();
    // Trajectory kind 4 is Cascade. Source 17 is the Antigravity CLI.
    tx.execute(
        "INSERT INTO trajectory_meta VALUES (?1,?2,4,17)",
        params![trajectory, conversation],
    )?;
    let time = now_ms().max(0) as u64;
    let mut stamp = Proto::default();
    stamp.number(1, time / 1000);
    stamp.number(2, (time % 1000) * 1_000_000);

    let mut workspace = Proto::default();
    workspace.bytes(1, uri);
    let mut metadata = Proto::default();
    metadata.bytes(1, &workspace.0);
    metadata.bytes(2, &stamp.0);
    metadata.bytes(3, Uuid::new_v4().to_string());
    metadata.bytes(6, conversation);
    metadata.bytes(7, uri);
    metadata.bytes(15, &doc.title);
    metadata.bytes(18, "default-cli-project");
    metadata.number(25, 1);
    tx.execute(
        "INSERT INTO trajectory_metadata_blob VALUES ('main',?1)",
        [metadata.0],
    )?;

    {
        let mut insert = tx.prepare(
            "INSERT INTO steps (idx, step_type, status, metadata, step_payload) VALUES (?1,?2,3,?3,?4)",
        )?;
        for (index, (role, text)) in doc.messages.iter().enumerate() {
            let user = *role == Role::User;
            let step_type = if user { 14 } else { 15 };
            let mut reference = Proto::default();
            reference.bytes(1, &trajectory);
            reference.number(2, index as u64);
            reference.bytes(4, conversation);

            let mut meta = Proto::default();
            meta.bytes(1, &stamp.0);
            meta.number(3, if user { 4 } else { 2 }); // user or model source
            meta.bytes(12, step_id(conversation, index as i64));
            meta.bytes(20, &reference.0);

            let mut body = Proto::default();
            if user {
                let mut part = Proto::default();
                part.bytes(1, text);
                body.bytes(2, text);
                body.bytes(3, part.0);
                let mut context = Proto::default();
                context.bytes(12, uri);
                body.bytes(12, context.0);
            } else {
                body.bytes(1, text);
                body.bytes(8, text);
                body.number(12, 2);
            }
            let mut step = Proto::default();
            step.number(1, step_type);
            step.number(4, 3); // completed
            step.bytes(5, &meta.0);
            step.bytes(if user { 19 } else { 20 }, body.0);
            insert.execute(params![index as i64, step_type as i64, meta.0, step.0])?;
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{Adapter, agy::AgyAdapter};

    #[test]
    fn native_history_round_trips_and_ingest_skips_the_imported_chat() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = AgyAdapter::new(dir.path().into());
        let doc = TransferDoc {
            title: "Test conversation".into(),
            cwd: "/tmp/frag test#".into(),
            messages: vec![
                (Role::User, "Prompt text".into()),
                (Role::Assistant, "Reply text".repeat(200)),
            ],
        };
        let written = write(dir.path(), &doc).unwrap();
        assert!(!written.path.exists(), "staged data is not discoverable");
        written.publish().unwrap();
        let native = adapter.parse(&written.path, 0).unwrap();
        assert_eq!(native.meta.cwd.as_deref(), Some(doc.cwd.as_str()));
        assert_eq!(
            native
                .items
                .iter()
                .map(|i| i.text.clone().unwrap())
                .collect::<Vec<_>>(),
            doc.messages
                .into_iter()
                .map(|(_, text)| text)
                .collect::<Vec<_>>()
        );
        assert!(
            adapter
                .parse(&written.path, written.import_offset)
                .unwrap()
                .items
                .is_empty()
        );
        let db = Connection::open(&written.path).unwrap();
        db.execute("DELETE FROM steps WHERE idx=1", []).unwrap();
        let rewound = adapter.parse(&written.path, written.import_offset).unwrap();
        assert!(rewound.lost_imported_history);
    }
}
