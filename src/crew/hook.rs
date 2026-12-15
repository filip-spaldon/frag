use super::{db, tools::Scope};
use crate::config::Paths;
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde_json::{Value, json};
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) const BEFORE_EDIT: &str = "before_edit";
const DEADLINE: Duration = Duration::from_secs(5);

/// The crew plugin of a Claude role: the edit hook and the subagents the role may use
/// (`agents/<name>.md`, only these).
pub(super) fn plugin(generated: &Path, agents: &[(String, std::path::PathBuf)]) -> Result<tempfile::TempDir> {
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
    if !agents.is_empty() {
        std::fs::create_dir(root.join("agents"))?;
        for (name, file) in agents {
            std::fs::copy(file, root.join("agents").join(format!("{name}.md")))
                .with_context(|| format!("copying subagent {name}"))?;
        }
    }
    Ok(dir)
}

/// Preserve the plugin namespace (including references between skills) without
/// loading its manifest, commands, hooks or servers. Only the skill folders are linked.
pub(super) fn skill_plugin(root: &Path, index: usize, name: &str, skills: &[std::path::PathBuf]) -> Result<std::path::PathBuf> {
    let dir = root.join(format!("plugin-{index}"));
    std::fs::create_dir_all(dir.join(".claude-plugin"))?;
    std::fs::write(dir.join(".claude-plugin/plugin.json"), json!({"name":name}).to_string())?;
    std::fs::create_dir(dir.join("skills"))?;
    for skill in skills {
        let leaf = skill.file_name().context("missing plugin skill name")?;
        std::os::unix::fs::symlink(skill, dir.join("skills").join(leaf))?;
    }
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
    let conn = crate::store::DatabaseFile::existing(&paths.db)?.connect(rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_millis(100))?;
    let tx = edit_tx(&conn)?;
    let scope = Scope::bind_driver(&tx, crew.to_str().context("invalid crew ID")?,
        std::env::var("FRAG_ROLE")?.parse()?, &std::env::var("FRAG_SESSION_ID")?, &std::env::var("FRAG_CREW_DRIVER")?)?;
    let (id, turn) = enqueue(&tx, &scope, &path)?;
    tx.commit()?;
    wait(&conn, &scope, id, &turn, until)
}

fn edit_tx(conn: &Connection) -> Result<Transaction<'_>> {
    Ok(Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?)
}

pub(super) fn enqueue(conn: &Connection, scope: &Scope, path: &str) -> Result<(i64, String)> {
    let turn = scope.current_turn(conn)?;
    let id = db::enqueue(conn, &scope.sid, scope.role, &turn, BEFORE_EDIT, &json!({"path":path}))?;
    Ok((id, turn))
}

pub(super) fn wait(conn: &Connection, scope: &Scope, id: i64, turn: &str, until: Instant) -> Result<()> {
    while Instant::now() < until {
        let (status, answer) = db::inbox_result(conn, &scope.sid, id)?;
        match status.as_str() {
            "handled" => {
                ensure!(scope.current_turn(conn)? == turn, "crew edit turn has ended");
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

#[cfg(test)]
#[test]
fn hook_takes_write_lock_before_reading_the_binding() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("hook.db");
    let conn = Connection::open(&file)?;
    conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE test (id INTEGER);")?;
    let other = Connection::open(&file)?;
    other.busy_timeout(Duration::ZERO)?;
    let tx = edit_tx(&conn)?;
    let err = other.execute("INSERT INTO test VALUES (1)", []).unwrap_err();
    assert_eq!(err.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseBusy));
    tx.commit()?;
    other.execute("INSERT INTO test VALUES (1)", [])?;
    Ok(())
}
