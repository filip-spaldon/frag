use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const AGENTS: [&str; 3] = ["claude", "codex", "agy"];
const NATIVE_ID: &str = "4c1d77e0-0000-0000-0000-000000000001";
const STUB: &str = r#"
[ -z "${FRAG_CREW+x}${FRAG_CREW_DRIVER+x}${FRAG_CREW_EXECUTABLE+x}${FRAG_ROLE+x}${FRAG_SESSION_ID+x}" ] || exit 99
[ -z "${ANTIGRAVITY_GEMINI_DIR+x}" ] || [ "$0" != "$PATH/agy" ] || exit 98
printf '%s\0' "$PWD" "${CLAUDE_CONFIG_DIR:-${CODEX_HOME:-$HOME}}"
for arg do printf '%s\0' "$arg"; done
exit 37
"#;

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let f = Self { root };
        for subdir in ["config/frag", "bin", "home", "work"] {
            fs::create_dir_all(f.path(subdir)).unwrap();
        }
        let mut cfg = "[frag]\nagents = ['claude', 'codex', 'agy']\n".to_string();
        for agent in AGENTS {
            fs::create_dir_all(f.path(&format!("data/frag/env/{agent}"))).unwrap();
            f.stub(agent, STUB);
            cfg.push_str(&format!("[agents.{agent}]\nbinary = {:?}\n", f.path(&format!("bin/{agent}"))));
        }
        fs::write(f.path("config/frag/config.toml"), cfg).unwrap();
        f
    }

    fn path(&self, path: &str) -> PathBuf {
        self.root.path().join(path)
    }

    fn stub(&self, agent: &str, body: &str) {
        let path = self.path(&format!("bin/{agent}"));
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_frag"));
        cmd.env_clear().env("PATH", self.path("bin")).env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("config")).env("XDG_DATA_HOME", self.path("data"))
            .env("XDG_STATE_HOME", self.path("state")).env("ANTIGRAVITY_GEMINI_DIR", self.path("unused"))
            .env("FRAG_CREW", "test").env("FRAG_ROLE", "test").env("FRAG_CREW_DRIVER", "test")
            .env("FRAG_CREW_EXECUTABLE", "test").env("FRAG_SESSION_ID", "test")
            .current_dir(self.path("work"));
        cmd
    }

    fn db(&self) -> PathBuf {
        self.path("data/frag/frag.db")
    }
}

fn fields(bytes: &[u8]) -> Vec<OsString> {
    bytes.strip_suffix(&[0]).unwrap().split(|byte| *byte == 0)
        .map(|field| OsString::from_vec(field.to_vec())).collect()
}

#[test]
fn direct_agents_keep_home_cwd_arguments_exit_code_and_shared_mcp() {
    let f = Fixture::new();
    fs::write(f.path("config/frag/AGENTS.md"), "Shared fixture instructions").unwrap();
    fs::write(f.path("config/frag/mcp.local.toml"),
        "[servers.private]\ncommand = 'tool'\nenv = { TOKEN = 'test-secret' }\n").unwrap();
    let args = ["--help".into(), "--version".into(), "-x".into(), "--".into(), "two words".into(),
        "".into(), OsString::from_vec(vec![0xff])];

    for agent in AGENTS {
        let out = f.command().arg(agent).args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(37), "{agent}: {:?}", out);
        assert!(out.stderr.is_empty(), "{:?}", out);
        let received = fields(&out.stdout);
        assert_eq!(received[0], f.path("work"));
        let home = f.path(&format!("data/frag/env/{agent}"));
        assert_eq!(received[1], home);
        let passed = &received[2..];
        assert!(passed.ends_with(&args));
        assert!(!out.stdout.windows(b"test-secret".len()).any(|part| part == b"test-secret"));

        match agent {
            "claude" => {
                assert_eq!(passed[0], "--mcp-config");
                assert_eq!(passed[2], "--append-system-prompt-file");
                assert_eq!(&passed[4..], &args);
                let mcp_path = PathBuf::from(&passed[1]);
                assert_eq!(fs::metadata(&mcp_path).unwrap().permissions().mode() & 0o777, 0o600);
                let mcp: serde_json::Value = serde_json::from_slice(&fs::read(mcp_path).unwrap()).unwrap();
                assert_eq!(mcp["mcpServers"]["private"]["env"]["TOKEN"], "test-secret");
                assert_eq!(mcp["mcpServers"]["frag"]["args"], serde_json::json!(["mcp"]));
                assert!(mcp["mcpServers"]["frag"]["env"].is_null());
                assert!(fs::read_to_string(&passed[3]).unwrap().contains("Shared fixture instructions"));
            }
            "codex" => {
                assert_eq!(passed, &args);
                let config = home.join("config.toml");
                assert_eq!(fs::metadata(&config).unwrap().permissions().mode() & 0o777, 0o600);
                let cfg: toml::Value = toml::from_str(&fs::read_to_string(config).unwrap()).unwrap();
                let mcp = &cfg["mcp_servers"];
                assert_eq!(mcp["private"]["env"]["TOKEN"].as_str(), Some("test-secret"));
                assert_eq!(mcp["frag"]["args"].as_array().unwrap().len(), 1);
                assert_eq!(mcp["frag"]["args"].as_array().unwrap()[0].as_str(), Some("mcp"));
                assert!(mcp["frag"]["env"].get("FRAG_CREW").is_none());
                assert!(fs::read_to_string(home.join("AGENTS.md")).unwrap().contains("Shared fixture instructions"));
                assert!(!f.path("config/frag/codex/config.toml").exists());
            }
            "agy" => {
                assert_eq!(passed, &args);
                let config = home.join(".gemini/config/mcp_config.json");
                assert_eq!(fs::metadata(&config).unwrap().permissions().mode() & 0o777, 0o600);
                let cfg: serde_json::Value = serde_json::from_slice(&fs::read(config).unwrap()).unwrap();
                assert_eq!(cfg["mcpServers"]["private"]["env"]["TOKEN"], "test-secret");
                assert_eq!(cfg["mcpServers"]["frag"]["args"], serde_json::json!(["mcp"]));
                assert!(cfg["mcpServers"]["frag"]["env"]["FRAG_CREW"].is_null());
            }
            _ => unreachable!(),
        }

        let out = f.command().arg(agent).output().unwrap();
        assert_eq!(out.status.code(), Some(37), "{out:?}");
        assert_eq!(fields(&out.stdout).len(), if agent == "claude" { 6 } else { 2 });
    }
    assert!(!f.db().exists());
}

#[test]
fn direct_agent_signal_is_preserved() {
    let f = Fixture::new();
    f.stub("codex", "kill -TERM $$");
    assert_eq!(f.command().arg("codex").status().unwrap().signal(), Some(libc::SIGTERM));
}

#[test]
fn codex_sync_preserves_native_mcp_and_keeps_generated_credentials_private() {
    let f = Fixture::new();
    let shared = f.path("config/frag/codex/config.toml");
    fs::create_dir_all(shared.parent().unwrap()).unwrap();
    fs::write(&shared, "[mcp_servers.native]\ncommand = 'native'\nenabled = false\n").unwrap();
    let mcp = f.path("config/frag/mcp.local.toml");
    fs::write(&mcp, "[servers.private]\ncommand = 'shared'\nenv = { TOKEN = 'test-secret' }\n
        [servers.native]\ncommand = 'duplicate'\n").unwrap();
    assert_eq!(f.command().arg("codex").output().unwrap().status.code(), Some(37));

    let home = f.path("data/frag/env/codex/config.toml");
    let text = fs::read_to_string(&home).unwrap();
    fs::write(&home, format!("{text}\n[mcp_servers.added]\ncommand = 'added'\n")).unwrap();
    fs::remove_file(mcp).unwrap();
    assert_eq!(f.command().arg("codex").output().unwrap().status.code(), Some(37));
    let text = fs::read_to_string(&shared).unwrap();
    let config: toml::Value = toml::from_str(&text).unwrap();
    let servers = &config["mcp_servers"];
    assert_eq!(servers["native"]["command"].as_str(), Some("native"));
    assert_eq!(servers["native"]["enabled"].as_bool(), Some(false));
    assert_eq!(servers["added"]["command"].as_str(), Some("added"));
    assert!(servers.get("private").is_none());
    assert!(servers.get("frag").is_none());
    assert!(!text.contains("test-secret"));
    assert!(!fs::read_to_string(home).unwrap().contains("test-secret"));
}

#[test]
fn broken_config_warns_once_and_direct_launch_and_login_use_existing_home() {
    let f = Fixture::new();
    fs::write(f.path("config/frag/config.toml"), "[broken\ntoken = 'test-secret'").unwrap();
    let out = f.command().args(["claude", "--resume"]).output().unwrap();
    assert_eq!(out.status.code(), Some(37));
    assert_eq!(&fields(&out.stdout)[2..], &["--resume"]);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.contains("using the existing Claude home"), "{stderr}");
    assert!(!stderr.contains("test-secret"));

    f.stub("codex", "[ \"$*\" = login ] && [ -d \"$CODEX_HOME\" ]");
    let out = f.command().args(["login", "codex"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8(out.stderr).unwrap().lines().count(), 1);
    assert!(!f.db().exists());
}

#[test]
fn failed_sync_or_render_starts_claude_without_injection() {
    let f = Fixture::new();
    fs::create_dir_all(f.path("config/frag/claude")).unwrap();
    fs::write(f.path("config/frag/claude/settings.json"), "invalid json").unwrap();
    let out = f.command().args(["claude", "--version"]).output().unwrap();
    assert_eq!(out.status.code(), Some(37));
    assert_eq!(&fields(&out.stdout)[2..], &["--version"]);
    assert_eq!(String::from_utf8(out.stderr).unwrap().lines().count(), 1);

    let generated = f.path("data/frag/generated/codex");
    fs::remove_dir_all(&generated).unwrap();
    fs::write(generated, "").unwrap();
    let out = f.command().args(["claude", "--help"]).output().unwrap();
    assert_eq!(out.status.code(), Some(37));
    assert_eq!(&fields(&out.stdout)[2..], &["--help"]);
    assert_eq!(String::from_utf8(out.stderr).unwrap().lines().count(), 1);
    assert!(!f.db().exists());
}

#[test]
fn locked_and_newer_database_are_left_alone_by_launch_and_login() {
    let f = Fixture::new();
    let db = rusqlite::Connection::open(f.db()).unwrap();
    db.execute_batch("PRAGMA user_version=999; CREATE TABLE keep (id INTEGER); BEGIN EXCLUSIVE;").unwrap();
    let original = fs::read(f.db()).unwrap();
    f.stub("codex", "[ \"$*\" = login ] && [ -d \"$CODEX_HOME\" ]");
    for locked in [true, false] {
        let out = f.command().args(["claude", "--resume", NATIVE_ID]).output().unwrap();
        assert_eq!(out.status.code(), Some(37), "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
        let out = f.command().args(["login", "codex"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
        assert_eq!(fs::read(f.db()).unwrap(), original);
        assert!(fs::read_dir(f.path("data/frag")).unwrap().all(|e| {
            let name = e.unwrap().file_name();
            name == "frag.db" || !name.to_string_lossy().contains("frag.db")
        }));
        if locked { db.execute_batch("ROLLBACK;").unwrap(); }
    }
}

#[test]
fn warns_for_explicit_native_ids_in_running_crews() {
    let f = Fixture::new();
    let db = rusqlite::Connection::open(f.db()).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL;
        CREATE TABLE crews(session_id, status);
        CREATE TABLE crew_roles(session_id, agent, native_id);
        INSERT INTO crews VALUES ('crew', 'running');").unwrap();
    for agent in AGENTS {
        db.execute("INSERT INTO crew_roles VALUES ('crew', ?1, ?2)", [agent, NATIVE_ID]).unwrap();
        let args = match agent {
            "claude" => vec!["claude".into(), "-r".into(), NATIVE_ID.into()],
            "codex" => vec!["codex".into(), "exec".into(), "resume".into(), NATIVE_ID.into()],
            _ => vec!["agy".into(), format!("--conversation={NATIVE_ID}")],
        };
        let out = f.command().args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(37));
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(stderr.contains(&format!("native session {NATIVE_ID} belongs to a running crew")));
    }
    for args in [["claude", "--", NATIVE_ID], ["codex", "resume", "--last"]] {
        assert!(f.command().args(args).output().unwrap().stderr.is_empty());
    }
    db.execute("UPDATE crews SET status='done'", []).unwrap();
    assert!(f.command().args(["claude", "--resume", NATIVE_ID]).output().unwrap().stderr.is_empty());
}

#[test]
fn missing_program_or_home_has_a_recovery_command() {
    let f = Fixture::new();
    fs::remove_file(f.path("bin/agy")).unwrap();
    let out = f.command().arg("agy").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8(out.stderr).unwrap().contains("install `agy`"));
    fs::remove_dir_all(f.path("data/frag/env/claude")).unwrap();
    let out = f.command().args(["login", "claude"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8(out.stderr).unwrap().contains("run `frag setup` and select claude"));
}

#[test]
fn next_frag_start_sweeps_only_dead_direct_agent_files() {
    let f = Fixture::new();
    f.stub("claude", "printf '%s\\n' \"$2\"; read -r done");
    let mut child = f.command().arg("claude").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut path = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut path).unwrap();
    let path = PathBuf::from(path.trim());
    assert!(path.file_name().unwrap().to_string_lossy().starts_with(&format!("direct-mcp-{}-", child.id())));
    assert!(f.command().arg("--help").output().unwrap().status.success());
    assert!(path.is_file());
    child.kill().unwrap();
    child.wait().unwrap();
    let help = f.command().arg("--help").output().unwrap();
    assert!(String::from_utf8(help.stdout).unwrap().contains("Direct fallback: frag claude"));
    assert!(!path.exists());
    assert!(f.path("data/frag/generated/claude/instructions.md").exists());
    let fatal = f.command().stdin(Stdio::null()).output().unwrap();
    assert!(String::from_utf8(fatal.stderr).unwrap().contains("the agents still work: frag claude"));
}
