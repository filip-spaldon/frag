use std::fs;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct RunningServer(Child);

impl Drop for RunningServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn compose_dockerfile_and_env_example_match_fresh_server_rules() {
    let dir = crate_dir();
    let compose = fs::read_to_string(dir.join("docker-compose.yml")).expect("read docker-compose.yml");
    let dockerfile = fs::read_to_string(dir.join("Dockerfile")).expect("read Dockerfile");
    let env_example = fs::read_to_string(dir.join(".env.example")).expect("read .env.example");

    // Pinned versions as the repo has them now; no :latest tags.
    assert!(compose.contains("image: pgvector/pgvector:pg19"), "postgres image pinned to pg19");
    assert!(!compose.contains(":latest"), "no unpinned :latest image in docker-compose.yml");
    assert!(dockerfile.contains("FROM rust:1-bookworm AS builder"));
    assert!(dockerfile.contains("FROM debian:bookworm-slim AS runtime"));

    // Named volume for PG 19 layout, health checks, restart policy.
    assert!(compose.contains("frag_pgdata:/var/lib/postgresql"));
    assert!(!compose.contains("/var/lib/postgresql/data"));
    assert_eq!(compose.matches("restart: unless-stopped").count(), 2, "restart policy on postgres and frag-server");
    assert_eq!(compose.matches("healthcheck:").count(), 2, "healthcheck on postgres and frag-server");

    // No published database port; server bound to 127.0.0.1 only.
    let pg_section = compose
        .split("  frag-server:")
        .next()
        .expect("postgres section before frag-server");
    assert!(!pg_section.contains("ports:"), "postgres must not publish a host port");
    assert!(compose.contains("127.0.0.1:${FRAG_PORT:-8787}:8787"));

    // Non-root containers.
    assert!(pg_section.contains("user: postgres"), "postgres container runs as non-root postgres user");
    assert!(compose.contains("user: \"10001:10001\""), "frag-server container runs as non-root uid 10001");
    assert!(dockerfile.contains("USER frag"));
    assert!(dockerfile.contains("--healthcheck"));

    // Secrets only from .env; no hardcoded default password; example holds no real secrets.
    assert!(!compose.contains("frag_change_me"), "no hardcoded password in docker-compose.yml");
    assert!(compose.contains("${FRAG_PG_PASSWORD:?"));
    assert!(compose.contains("${FRAG_BOOTSTRAP_SECRET:?"));
    assert!(!env_example.contains("frag_change_me"));
    assert!(env_example.lines().any(|l| l == "FRAG_PG_PASSWORD="), "empty FRAG_PG_PASSWORD in .env.example");
    assert!(env_example.lines().any(|l| l == "FRAG_BOOTSTRAP_SECRET="), "empty FRAG_BOOTSTRAP_SECRET in .env.example");
}

#[test]
fn deploy_scripts_exist_and_validate_arguments() {
    let deploy = crate_dir().join("deploy");
    let backup = deploy.join("backup.sh");
    let restore = deploy.join("restore.sh");
    assert!(backup.is_file(), "backup.sh missing");
    assert!(restore.is_file(), "restore.sh missing");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for script in [&backup, &restore] {
            let mode = fs::metadata(script).unwrap().permissions().mode();
            assert_ne!(mode & 0o111, 0, "{} must be executable", script.display());
        }
    }

    let out = Command::new(&backup).output().unwrap();
    assert!(!out.status.success(), "backup.sh without args must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).to_ascii_lowercase().contains("usage"),
        "expected usage message: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let tmp = std::env::temp_dir().join(format!("frag-deploy-check-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let existing = tmp.join("existing.dump");
    fs::write(&existing, b"keep").unwrap();

    let out = Command::new(&backup)
        .env("FRAG_DATABASE_URL", "postgres://invalid@127.0.0.1:1/none")
        .arg(&existing)
        .output()
        .unwrap();
    assert!(!out.status.success(), "backup.sh must refuse to overwrite an existing file");
    assert_eq!(fs::read(&existing).unwrap(), b"keep");

    let missing = tmp.join("missing.dump");
    let out = Command::new(&restore)
        .env("FRAG_DATABASE_URL", "postgres://invalid@127.0.0.1:1/none")
        .arg(&missing)
        .output()
        .unwrap();
    assert!(!out.status.success(), "restore.sh must fail on missing backup file");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn healthcheck_flag_probes_live_server_and_fails_when_down() {
    let bin = Path::new(env!("CARGO_BIN_EXE_frag-server"));
    // Not one the system gives to connections: the one that waits for the server below could get that port itself. And not
    // tried with a listener: a process that another test starts at that moment has it, too, until its program begins.
    let port = (20_000..30_000).skip(std::process::id() as usize % 9_000).find(|port| TcpStream::connect(("127.0.0.1", *port)).is_err()).unwrap();
    let bind = format!("127.0.0.1:{port}");

    let server = RunningServer(
        Command::new(bin)
            .args(["--bind", &bind, "--memory-only"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn frag-server"),
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if TcpStream::connect(&bind).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let ok = Command::new(bin)
        .args(["--healthcheck", "--bind", &bind])
        .output()
        .expect("run --healthcheck");
    assert!(
        ok.status.success(),
        "--healthcheck failed on live server: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    // 0.0.0.0:<port> (used inside containers) must probe 127.0.0.1:<port>.
    let ok_any = Command::new(bin)
        .args(["--healthcheck", "--bind", &format!("0.0.0.0:{port}")])
        .output()
        .expect("run --healthcheck on 0.0.0.0");
    assert!(
        ok_any.status.success(),
        "--healthcheck failed for 0.0.0.0 bind: {}",
        String::from_utf8_lossy(&ok_any.stderr)
    );

    drop(server);

    let down = Command::new(bin)
        .args(["--healthcheck", "--bind", &bind])
        .output()
        .expect("run --healthcheck after stop");
    assert!(!down.status.success(), "--healthcheck must fail once server stops");
}
