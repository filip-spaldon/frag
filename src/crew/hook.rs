use super::{db, tools::Scope};
use crate::config::Paths;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) const BEFORE_EDIT: &str = "before_edit";
const DEADLINE: Duration = Duration::from_secs(5);

pub(super) fn plugin(generated: &Path) -> Result<tempfile::TempDir> {
    let dir = tempfile::Builder::new().prefix("frag-crew-plugin-").tempdir_in(generated)?;
    let root = dir.path();
    std::fs::create_dir(root.join(".claude-plugin"))?;
    std::fs::write(root.join(".claude-plugin/plugin.json"), r#"{"name":"frag-crew-capture","version":"1.0.0"}"#)?;
    std::fs::create_dir(root.join("hooks"))?;
    // LIVE-CHECK: Phase 0 loaded a plugin and used synthetic PreToolUse stdin.
    // Verify Claude blocks an authenticated Edit when this command exits 2.
    let config = json!({"hooks":{"PreToolUse":[{
        "matcher":"Write|Edit|MultiEdit|NotebookEdit",
        "hooks":[{"type":"command","command":"\"$FRAG_CREW_EXECUTABLE\" crew hook pre-tool","timeout":6}]
    }]}});
    std::fs::write(root.join("hooks/hooks.json"), config.to_string())?;
    Ok(dir)
}

pub(super) fn edit_path(input: impl Read) -> Result<Option<String>> {
    const MAX_HOOK_BYTES: u64 = 4 << 20;
    let mut bytes = Vec::new();
    input.take(MAX_HOOK_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_HOOK_BYTES, "Claude hook input exceeds limit");
    let value: Value = serde_json::from_slice(&bytes).context("invalid Claude hook JSON")?;
    if value["hook_event_name"] != "PreToolUse" { return Ok(None); }
    let field = match value["tool_name"].as_str() {
        Some("Write" | "Edit" | "MultiEdit") => "file_path",
        Some("NotebookEdit") => "notebook_path",
        _ => return Ok(None),
    };
    let path = value["tool_input"][field].as_str().filter(|path| !path.is_empty() && !path.contains('\0'))
        .context("Claude edit is missing its path")?;
    Ok(Some(path.into()))
}

pub(super) fn run() -> Result<()> {
    let Some(crew) = std::env::var_os("FRAG_CREW") else { return Ok(()); };
    let Some(path) = edit_path(std::io::stdin().lock())? else { return Ok(()); };
    let until = Instant::now() + DEADLINE;
    let paths = Paths::from_env()?;
    // The parent engine created the store. A hook must never initialize or migrate it.
    let conn = rusqlite::Connection::open_with_flags(&paths.db, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_millis(100))?;
    let tx = conn.unchecked_transaction()?;
    let scope = Scope::bind_driver(&tx, crew.to_str().context("invalid crew ID")?,
        std::env::var("FRAG_ROLE")?.parse()?, &std::env::var("FRAG_SESSION_ID")?, &std::env::var("FRAG_CREW_DRIVER")?)?;
    let id = enqueue(&tx, &scope, &path)?;
    tx.commit()?;
    wait(&conn, &scope, id, until)
}

pub(super) fn enqueue(conn: &rusqlite::Connection, scope: &Scope, path: &str) -> Result<i64> {
    let turn = scope.current_turn(conn)?;
    db::enqueue(conn, &scope.sid, scope.role, &turn, BEFORE_EDIT, &json!({"path":path}))
}

pub(super) fn wait(conn: &rusqlite::Connection, scope: &Scope, id: i64, until: Instant) -> Result<()> {
    while Instant::now() < until {
        let (status, answer) = db::inbox_result(conn, &scope.sid, id)?;
        match status.as_str() {
            "handled" => {
                ensure!(scope.current_turn(conn)? == scope.turn, "crew edit turn has ended");
                return Ok(());
            }
            "pending" => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let reason = answer.and_then(|s| serde_json::from_str::<String>(&s).ok()).unwrap_or(status);
                bail!("frag edit capture: {reason}");
            }
        }
    }
    db::cancel_pending_user(conn, &scope.sid, id, "edit capture timed out")?;
    bail!("frag edit capture timed out");
}
