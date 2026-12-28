use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod support;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn server_bin() -> PathBuf {
    let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug/frag-server");
    assert!(
        bin.is_file(),
        "frag-server binary not found at {} (run `cargo build --offline -p frag-server` first)",
        bin.display()
    );
    bin
}

fn start_server(database_url: &str, bootstrap_secret: &str) -> (Server, String) {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let bind = format!("127.0.0.1:{port}");
    let bin = server_bin();
    let child = Command::new(&bin)
        .args([
            "--bind",
            &bind,
            "--database-url",
            database_url,
            "--bootstrap-secret",
            bootstrap_secret,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn frag-server");
    let server = Server(child);

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let probe = Command::new(&bin)
            .args(["--healthcheck", "--bind", &bind])
            .output()
            .expect("run frag-server --healthcheck");
        if probe.status.success() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "frag-server on {bind} did not become healthy: {}",
            String::from_utf8_lossy(&probe.stderr)
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    (server, format!("http://{bind}"))
}

fn find_program(name: &str) -> PathBuf {
    for dir in std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default()
    {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("required test helper '{name}' not found on PATH");
}

fn prepare_member_home(root: &Path) -> PathBuf {
    for dir in [
        "bin",
        "home/.claude/projects",
        "home/.codex",
        "home/.gemini",
        "config/frag",
        "data",
        "state",
        "cache",
        "runtime",
        "work/app",
        "work/personal-diary",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    // Expose only curl inside the isolated PATH so frag never sees host agents or dispatchers.
    symlink(find_program("curl"), root.join("bin/curl")).unwrap();
    root.join("home")
}

fn frag_cmd(root: &Path, cwd: &Path) -> Command {
    let mut cmd = support::isolated(env!("CARGO_BIN_EXE_frag"), root, &root.join("home"));
    cmd.current_dir(cwd);
    cmd
}

fn curl_json(
    method: &str,
    url: &str,
    jar: Option<&Path>,
    bearer: Option<&str>,
    body: Option<&Value>,
) -> Value {
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "--fail-with-body", "-X", method]);
    if let Some(jar) = jar {
        cmd.arg("-b").arg(jar).arg("-c").arg(jar);
    }
    if let Some(tok) = bearer {
        cmd.args(["-H", &format!("Authorization: Bearer {tok}")]);
    }
    if let Some(payload) = body {
        cmd.args(["-H", "Content-Type: application/json", "-d", &payload.to_string()]);
    }
    cmd.arg(url);
    let out = cmd.output().expect("run curl");
    assert!(
        out.status.success(),
        "{method} {url} failed ({}): {}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("parse JSON response")
}

fn write_claude_transcript(home: &Path, native_id: &str, cwd: &Path, ts_ms: i64, prompt: &str, reply: &str) {
    let iso = |ms: i64| {
        chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .to_rfc3339_opts(SecondsFormat::Millis, true)
    };
    let path = home.join(format!(".claude/projects/proj/{native_id}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = fs::File::create(&path).unwrap();
    let u = json!({
        "type": "user",
        "uuid": format!("u-{native_id}"),
        "timestamp": iso(ts_ms),
        "cwd": cwd,
        "message": {"role": "user", "content": prompt},
    });
    let a = json!({
        "type": "assistant",
        "uuid": format!("a-{native_id}"),
        "timestamp": iso(ts_ms + 1_000),
        "cwd": cwd,
        "message": {"role": "assistant", "content": [{"type": "text", "text": reply}]},
    });
    writeln!(file, "{u}").unwrap();
    writeln!(file, "{a}").unwrap();
}

fn mcp_exchange(root: &Path, cwd: &Path, requests: &[Value]) -> Vec<Value> {
    let mut child = frag_cmd(root, cwd)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn frag mcp");
    {
        let mut stdin = child.stdin.take().unwrap();
        for req in requests {
            writeln!(stdin, "{req}").unwrap();
        }
        stdin.flush().unwrap();
    }
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let mut replies = Vec::new();
    for line in stdout.lines() {
        let line = line.unwrap();
        if !line.trim().is_empty() {
            replies.push(serde_json::from_str(&line).expect("parse MCP JSON-RPC line"));
        }
    }
    let status = child.wait().unwrap();
    assert!(status.success(), "frag mcp exited with {status}");
    replies
}

fn mcp_tool_text(reply: &Value) -> &str {
    assert!(
        reply["result"]["isError"].as_bool() != Some(true),
        "MCP tool returned error: {reply}"
    );
    reply["result"]["content"][0]["text"]
        .as_str()
        .expect("MCP text content")
}

/// End-to-end test against a real `frag-server` and throwaway PostgreSQL database:
/// Member A solves a problem in a bound folder and shares it; Member A also has private sessions
/// (both outside the bound folder and explicitly private inside it). Member B gets A's shared
/// solution from `project_brief` and `history_search` via `frag mcp`, and receives nothing private.
#[test]
#[ignore = "needs FRAG_TEST_DATABASE_URL and built frag-server"]
fn two_members_share_via_server_and_mcp() {
    let db_url = std::env::var("FRAG_TEST_DATABASE_URL")
        .expect("FRAG_TEST_DATABASE_URL must point at an empty throwaway PostgreSQL database");
    let bootstrap = "t37-bootstrap-secret";
    let (_server, base_url) = start_server(&db_url, bootstrap);

    let tmp = tempfile::tempdir().unwrap();
    let jar = tmp.path().join("admin.cookies");
    curl_json(
        "POST",
        &format!("{base_url}/admin/api/setup"),
        Some(&jar),
        None,
        Some(&json!({
            "username": "admin",
            "password": "throwaway-admin-password",
            "bootstrap_secret": bootstrap,
            "workspace_id": "eng",
            "workspace_name": "Engineering",
            "secret_policy": "strict",
            "auto_publish": "live"
        })),
    );
    let token_a = curl_json(
        "POST",
        &format!("{base_url}/admin/api/workspaces/eng/tokens"),
        Some(&jar),
        None,
        Some(&json!({"actor": "alice", "role": "rw"})),
    )["token"]
        .as_str()
        .unwrap()
        .to_string();
    let token_b = curl_json(
        "POST",
        &format!("{base_url}/admin/api/workspaces/eng/tokens"),
        Some(&jar),
        None,
        Some(&json!({"actor": "bob", "role": "rw"})),
    )["token"]
        .as_str()
        .unwrap()
        .to_string();

    let alice_dir = tempfile::tempdir().unwrap();
    let bob_dir = tempfile::tempdir().unwrap();
    let alice_home = prepare_member_home(alice_dir.path());
    let _bob_home = prepare_member_home(bob_dir.path());
    let alice_app = alice_dir.path().join("work/app");
    let alice_personal = alice_dir.path().join("work/personal-diary");
    let bob_app = bob_dir.path().join("work/app");

    // Both members join workspace `eng` bound to project `app`.
    for (root, cwd, token) in [
        (alice_dir.path(), &alice_app, &token_a),
        (bob_dir.path(), &bob_app, &token_b),
    ] {
        let mut join = frag_cmd(root, cwd)
            .args([
                "workspace",
                "join",
                &base_url,
                "--workspace",
                "eng",
                "--projects",
                "app",
                "--allow-insecure-http",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(join.stdin.take().unwrap(), "{token}").unwrap();
        let out = join.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "frag workspace join failed: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Timestamps strictly after join so automatic team binding applies to the shared session.
    let now_ms = Utc::now().timestamp_millis() + 2_000;
    // The private run is over when the shared session begins: while it lasts, all of its sessions are private.
    let (private_end, shared_ms) = (now_ms + 1_000, now_ms + 5_000);
    let shared_native = "0190b000-0000-7000-8000-000000000101";
    let private_personal_native = "0190b000-0000-7000-8000-000000000102";
    let private_in_app_native = "0190b000-0000-7000-8000-000000000103";

    // Mark the third session as private before it is indexed (the same state `frag open --private` records).
    {
        let db_path = alice_dir.path().join("data/frag/frag.db");
        let conn = rusqlite::Connection::open(&db_path).expect("open alice frag.db");
        conn.execute(
            "INSERT INTO private_starts(agent, native_id, cwd, before, started_at, ended_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                "claude",
                private_in_app_native,
                alice_app.to_string_lossy(),
                "[]",
                now_ms,
                private_end,
            ],
        )
        .expect("record private_starts row");
    }

    write_claude_transcript(
        &alice_home,
        shared_native,
        &alice_app,
        shared_ms,
        "How do we fix the osprey cache deadlock in app?",
        "Fixed the osprey cache deadlock by releasing the write lock before flushing the WAL in cache_flush.",
    );
    write_claude_transcript(
        &alice_home,
        private_personal_native,
        &alice_personal,
        now_ms,
        "Draft my personal notes about crimson-albatross-diary.",
        "Kept crimson-albatross-diary strictly inside your personal folder.",
    );
    write_claude_transcript(
        &alice_home,
        private_in_app_native,
        &alice_app,
        now_ms,
        "Private scratchpad in app about velvet-narwhal-private.",
        "Kept velvet-narwhal-private private in app and never shared with the team.",
    );

    // Alice indexes her transcripts and syncs with the team server.
    for args in [&["index"][..], &["workspace", "sync"][..]] {
        let out = frag_cmd(alice_dir.path(), &alice_app).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "alice frag {:?} failed: {}\n{}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Bob syncs and queries via `frag mcp` in Bob's own isolated home.
    let out = frag_cmd(bob_dir.path(), &bob_app)
        .args(["workspace", "sync"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "bob frag workspace sync failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let bob_app_str = bob_app.to_string_lossy().to_string();
    let replies = mcp_exchange(
        bob_dir.path(),
        &bob_app,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "clientInfo": {"name": "stub-agent", "version": "0.1"}
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "project_brief",
                    "arguments": {"goal": "osprey cache_flush", "cwd": &bob_app_str}
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "history_search",
                    "arguments": {"query": "osprey", "scope": "team", "cwd": &bob_app_str}
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "history_search",
                    "arguments": {"query": "crimson-albatross-diary", "scope": "team", "cwd": &bob_app_str}
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "history_search",
                    "arguments": {"query": "velvet-narwhal-private", "scope": "team", "cwd": &bob_app_str}
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "history_search",
                    "arguments": {"scope": "team", "cwd": &bob_app_str}
                }
            }),
        ],
    );
    assert_eq!(replies.len(), 6, "expected 6 MCP replies: {replies:?}");

    let init_instructions = replies[0]["result"]["instructions"].as_str().unwrap_or("");
    assert!(init_instructions.contains("project_brief"), "init instructions: {init_instructions}");

    let brief = mcp_tool_text(&replies[1]);
    assert!(brief.contains("releasing the write lock before flushing the WAL"), "project_brief missing shared solution:\n{brief}");
    assert!(!brief.contains("crimson-albatross-diary"), "private personal session leaked into brief:\n{brief}");
    assert!(!brief.contains("velvet-narwhal-private"), "private app session leaked into brief:\n{brief}");

    let search_shared = mcp_tool_text(&replies[2]);
    assert!(search_shared.contains("osprey") && search_shared.contains("alice"), "history_search missing shared session:\n{search_shared}");
    assert!(!search_shared.contains("crimson-albatross-diary"), "private personal session leaked:\n{search_shared}");
    assert!(!search_shared.contains("velvet-narwhal-private"), "private app session leaked:\n{search_shared}");

    let search_priv_personal = mcp_tool_text(&replies[3]);
    assert_eq!(search_priv_personal.trim(), "no matches", "personal private session leaked:\n{search_priv_personal}");

    let search_priv_app = mcp_tool_text(&replies[4]);
    assert_eq!(search_priv_app.trim(), "no matches", "app private session leaked:\n{search_priv_app}");

    let list_team = mcp_tool_text(&replies[5]);
    assert!(list_team.contains("osprey"), "team session list missing shared session:\n{list_team}");
    assert!(!list_team.contains("crimson-albatross-diary") && !list_team.contains("velvet-narwhal-private"), "private session in team list:\n{list_team}");
}

#[test]
fn backup_refuses_directory_created_during_dump() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("frag.dump");
    let dump = dir.path().join("pg_dump");
    fs::write(&dump, r#"#!/bin/sh
set -eu
mkdir "$BACKUP_DEST"
for arg; do
    case "$arg" in
        --file=*) printf 'fake dump' > "${arg#--file=}" ;;
    esac
done
"#).unwrap();
    fs::set_permissions(&dump, fs::Permissions::from_mode(0o700)).unwrap();
    symlink("/usr/bin/true", dir.path().join("pg_restore")).unwrap();
    let path = std::env::join_paths([dir.path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let result = Command::new("bash")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/frag-server/deploy/backup.sh"))
        .arg(&out)
        .env_clear()
        .env("PATH", path)
        .env("FRAG_DATABASE_URL", "postgresql://unused/frag")
        .env("BACKUP_DEST", &out)
        .output()
        .unwrap();
    assert!(!result.status.success(), "backup reported success after destination became a directory");
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0, "backup published inside destination directory");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3, "backup left a temporary file");
}

#[test]
fn restore_creates_and_isolates_a_new_target() {
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("frag.dump");
    fs::write(&dump, b"fake dump").unwrap();
    let psql = dir.path().join("psql");
    fs::write(&psql, r#"#!/bin/sh
set -eu
cat > "$COMMAND_LOG"
"#).unwrap();
    let pg_restore = dir.path().join("pg_restore");
    fs::write(&pg_restore, r#"#!/bin/sh
set -eu
printf '%s\n' "$@" >> "$COMMAND_LOG"
"#).unwrap();
    for program in [&psql, &pg_restore] {
        fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let log = dir.path().join("commands");
    let path = std::env::join_paths([dir.path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let result = Command::new("bash")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/frag-server/deploy/restore.sh"))
        .arg(&dump)
        .arg("recovered")
        .env_clear()
        .env("PATH", path)
        .env("FRAG_DATABASE_URL", "postgresql://unused/frag?sslmode=require")
        .env("COMMAND_LOG", &log)
        .output()
        .unwrap();
    assert!(result.status.success(), "restore failed: {}", String::from_utf8_lossy(&result.stderr));
    let calls = fs::read_to_string(&log).unwrap();
    let create = calls.find("CREATE DATABASE").unwrap();
    let revoke = calls.find("REVOKE CONNECT").unwrap();
    let allow = calls.find("ALLOW_CONNECTIONS true").unwrap();
    let restore = calls.find("--dbname=postgresql://unused/frag?sslmode=require&dbname=recovered").unwrap();
    assert!(create < revoke && revoke < allow && allow < restore, "{calls}");
    assert!(String::from_utf8_lossy(&result.stdout).contains("FRAG_DATABASE_URL"));
}

/// Exercises `crates/frag-server/deploy/backup.sh` and `restore.sh` against two throwaway
/// PostgreSQL databases: fills DB 1 through the server's HTTP API, backs up to custom format,
/// verifies restore refuses the existing DB 1, creates and restores DB 2, starts `frag-server`
/// on DB 2, and compares API responses.
#[test]
#[ignore = "needs source and restore URLs, database creation rights, pg_dump/pg_restore and built frag-server"]
fn backup_and_restore_roundtrip_via_api() {
    let src_db = std::env::var("FRAG_TEST_DATABASE_URL")
        .expect("FRAG_TEST_DATABASE_URL must point at empty throwaway DB 1");
    let dst_db = std::env::var("FRAG_TEST_RESTORE_DATABASE_URL")
        .expect("FRAG_TEST_RESTORE_DATABASE_URL must point at a nonexistent database on the same throwaway server");
    let db_name = |url: &str| url.split('?').next().unwrap().rsplit('/').next().unwrap().to_string();
    let src_name = db_name(&src_db);
    let dst_name = db_name(&dst_db);
    assert_ne!(src_name, dst_name, "source and restore databases must be distinct");

    let deploy = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/frag-server/deploy");
    let backup_sh = deploy.join("backup.sh");
    let restore_sh = deploy.join("restore.sh");
    let bootstrap = "t37-backup-bootstrap";

    let (server1, url1) = start_server(&src_db, bootstrap);
    let tmp = tempfile::tempdir().unwrap();
    let jar = tmp.path().join("admin.cookies");

    curl_json(
        "POST",
        &format!("{url1}/admin/api/setup"),
        Some(&jar),
        None,
        Some(&json!({
            "username": "admin",
            "password": "throwaway-admin-password",
            "bootstrap_secret": bootstrap,
            "workspace_id": "eng",
            "workspace_name": "Engineering",
            "secret_policy": "strict",
            "auto_publish": "live"
        })),
    );
    let token = curl_json(
        "POST",
        &format!("{url1}/admin/api/workspaces/eng/tokens"),
        Some(&jar),
        None,
        Some(&json!({"actor": "alice", "role": "rw"})),
    )["token"]
        .as_str()
        .unwrap()
        .to_string();

    curl_json(
        "PUT",
        &format!("{url1}/v1/workspaces/eng/instructions"),
        Some(&jar),
        None,
        Some(&json!({"content": "Always run cargo test before merge."})),
    );
    curl_json(
        "PUT",
        &format!("{url1}/v1/workspaces/eng/skills/deploy-check"),
        Some(&jar),
        None,
        Some(&json!({
            "description": "Pre-deploy checklist",
            "files": {"SKILL.md": "# Deploy Check\nVerify health endpoint.\n"}
        })),
    );
    curl_json(
        "POST",
        &format!("{url1}/v1/workspaces/eng/notes"),
        None,
        Some(&token),
        Some(&json!({
            "title": "Osprey WAL lock order",
            "description": "Release write lock before WAL flush",
            "body": "Always release the write lock before flushing the WAL to prevent the osprey deadlock.",
            "kind": "decision",
            "projects": ["app"],
            "topics": ["storage"]
        })),
    );
    let session_id = curl_json(
        "PUT",
        &format!("{url1}/v1/workspaces/eng/sessions/by-source/src-osprey-1"),
        None,
        Some(&token),
        Some(&json!({
            "rev": 1,
            "title": "Fix osprey deadlock",
            "summary": "Released write lock before WAL flush",
            "agent": "claude",
            "projects": ["app"],
            "from_turn": 0,
            "turns": [
                {"role": "user", "text": "Why does osprey deadlock on flush?"},
                {"role": "assistant", "text": "Because cache_flush holds the write lock across wal_flush."}
            ]
        })),
    )["id"]
        .as_str()
        .unwrap()
        .to_string();

    let snapshot = |base: &str| -> Value {
        let mut brief = curl_json(
            "POST",
            &format!("{base}/v1/workspaces/eng/brief"),
            None,
            Some(&token),
            Some(&json!({"project": "app", "goal": "osprey deadlock"})),
        );
        assert!(brief["generated_at"].as_str().is_some_and(|s| !s.is_empty()));
        brief.as_object_mut().unwrap().remove("generated_at");
        json!({
            "health": curl_json("GET", &format!("{base}/health"), None, None, None),
            "notes": curl_json("GET", &format!("{base}/v1/workspaces/eng/notes"), None, Some(&token), None),
            "sessions": curl_json("GET", &format!("{base}/v1/workspaces/eng/sessions"), None, Some(&token), None),
            "session_detail": curl_json("GET", &format!("{base}/v1/workspaces/eng/sessions/{session_id}"), None, Some(&token), None),
            "assets": curl_json("GET", &format!("{base}/v1/workspaces/eng/assets"), None, Some(&token), None),
            "search": curl_json(
                "POST",
                &format!("{base}/v1/workspaces/eng/search"),
                None,
                Some(&token),
                Some(&json!({"query": "osprey", "kinds": ["note", "session"]})),
            ),
            "brief": brief,
        })
    };

    let before = snapshot(&url1);
    let dump = tmp.path().join("frag.dump");

    // Back up DB 1.
    let out = Command::new(&backup_sh)
        .env("FRAG_DATABASE_URL", &src_db)
        .arg(&dump)
        .output()
        .expect("run backup.sh");
    assert!(
        out.status.success(),
        "backup.sh failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dump.is_file() && fs::metadata(&dump).unwrap().len() > 0);
    let mode = fs::metadata(&dump).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "backup dump must be 0600");

    // Refuse restoring into the existing DB 1.
    let refuse = Command::new(&restore_sh)
        .env("FRAG_DATABASE_URL", &src_db)
        .arg(&dump)
        .arg(&src_name)
        .output()
        .expect("run restore.sh on existing db");
    assert!(!refuse.status.success(), "restore.sh must refuse an existing database");
    let refuse_err = String::from_utf8_lossy(&refuse.stderr);
    assert!(
        refuse_err.to_ascii_lowercase().contains("already exists"),
        "expected 'already exists' error: {refuse_err}"
    );

    drop(server1);

    // Create DB 2 and restore into it.
    let restore = Command::new(&restore_sh)
        .env("FRAG_DATABASE_URL", &src_db)
        .arg(&dump)
        .arg(&dst_name)
        .output()
        .expect("run restore.sh to create new db");
    assert!(
        restore.status.success(),
        "restore.sh failed: {}\n{}",
        String::from_utf8_lossy(&restore.stdout),
        String::from_utf8_lossy(&restore.stderr)
    );

    // Start frag-server on DB 2 and compare API output (plus verify admin login survived).
    let (_server2, url2) = start_server(&dst_db, bootstrap);
    let jar2 = tmp.path().join("admin2.cookies");
    curl_json(
        "POST",
        &format!("{url2}/admin/api/login"),
        Some(&jar2),
        None,
        Some(&json!({"username": "admin", "password": "throwaway-admin-password"})),
    );
    let after = snapshot(&url2);
    assert_eq!(before, after, "restored server API output differs from source");
}
