use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

mod support;

fn fnv1a_update(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn tree_fingerprint(root: &Path) -> BTreeMap<String, (String, u64)> {
    fn walk(base: &Path, path: &Path, out: &mut BTreeMap<String, (String, u64)>) {
        let rel = path.strip_prefix(base).unwrap_or(path).to_string_lossy().into_owned();
        let Ok(md) = fs::symlink_metadata(path) else { return };
        if md.file_type().is_symlink() {
            let target = fs::read_link(path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            out.insert(rel, ("symlink".into(), fnv1a_update(0xcbf29ce484222325, target.as_bytes())));
        } else if md.is_dir() {
            out.insert(rel, ("dir".into(), 0));
            let mut entries: Vec<PathBuf> = fs::read_dir(path).into_iter().flatten().flatten().map(|e| e.path()).collect();
            entries.sort();
            for entry in entries {
                walk(base, &entry, out);
            }
        } else {
            let bytes = fs::read(path).unwrap();
            out.insert(rel, ("file".into(), fnv1a_update(0xcbf29ce484222325, &bytes)));
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn frag_cmd(root: &Path) -> Command {
    let mut cmd = support::isolated(env!("CARGO_BIN_EXE_frag"), root, &root.join("home"));
    cmd.current_dir(root.join("work"));
    cmd
}

#[test]
fn cli_tests_use_only_fixture_homes_and_programs() {
    let root = tempfile::tempdir().unwrap();
    let command = frag_cmd(root.path());
    let env: BTreeMap<_, _> = command.get_envs().collect();
    for (name, dir) in [("CLAUDE_CONFIG_DIR", "home/.claude"), ("CODEX_HOME", "home/.codex"),
        ("PATH", "bin"), ("XDG_RUNTIME_DIR", "runtime")] {
        assert_eq!(env.get(std::ffi::OsStr::new(name)).copied().flatten(),
            Some(root.path().join(dir).as_os_str()), "{name}");
    }
}

/// Stops the crews a test left running.
struct Crews(PathBuf);

impl Crews {
    fn pids(&self) -> Vec<i32> { frag::host::list(&self.0).iter().map(|host| host.pid).collect() }
}

impl Drop for Crews {
    fn drop(&mut self) {
        // SAFETY: plain syscalls for processes the test started.
        for pid in self.pids() { unsafe { libc::kill(pid, libc::SIGTERM) }; }
        let end = Instant::now() + Duration::from_secs(10);
        while !self.pids().is_empty() && Instant::now() < end { std::thread::sleep(Duration::from_millis(20)); }
    }
}

#[test]
fn solo_is_started_written_to_and_listed_by_its_own_command() {
    let root = tempfile::tempdir().unwrap();
    let crews = Crews(root.path().join("data/frag/run"));
    for dir in ["bin", "home", "config/frag", "data", "state", "cache", "work"] {
        fs::create_dir_all(root.path().join(dir)).unwrap();
    }
    // Solo does not hang on the switch of the crews.
    fs::write(root.path().join("config/frag/config.toml"),
        "[frag]\nagents = [\"claude\", \"codex\"]\ncrew = false\n[agents.claude]\nbinary = \"no-such-claude\"\n[agents.codex]\nbinary = \"no-such-codex\"\n").unwrap();
    let frag = |args: &[&str]| frag_cmd(root.path()).args(args).output().unwrap();
    let solo = |args: &[&str]| {
        let out = frag(&[&["solo"], args].concat());
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let speaks_of_neither = |text: &str| {
        let found = text.split(|c: char| !c.is_alphanumeric()).find(|word| ["coordinator", "crew", "crews", "role", "roles"].contains(&word.to_lowercase().as_str()));
        assert_eq!(found, None, "{text}");
    };
    assert_eq!(solo(&["ls"]), "no Solo sessions\n");
    let none = frag(&["solo", "new", "hello"]);
    assert!(!none.status.success() && String::from_utf8_lossy(&none.stderr).contains("no agent is here: install Claude Code"), "{none:?}");
    fs::write(root.path().join("config/frag/config.toml"),
        "[frag]\nagents = [\"claude\"]\n[agents.claude]\nbinary = \"no-such-claude\"\n").unwrap();
    let none = frag(&["crew", "new", "hello"]);
    assert!(!none.status.success() && String::from_utf8_lossy(&none.stderr).contains("no agent is here: install Claude Code"), "{none:?}");
    assert!(crews.pids().is_empty() && solo(&["ls"]) == "no Solo sessions\n" && frag(&["crew", "ls"]).stdout == b"no crews\n", "nothing is made for it");
    fs::write(root.path().join("config/frag/config.toml"),
        "[frag]\nagents = [\"claude\", \"codex\"]\ncrew = false\n[agents.claude]\nbinary = \"/usr/bin/false\"\n[agents.codex]\nbinary = \"/usr/bin/false\"\n").unwrap();
    let out = solo(&["new", "hello"]);
    assert_eq!(crews.pids().len(), 1, "it has a process of its own");
    assert!(out.contains("> hello") && out.contains("Claude"), "{out}");
    speaks_of_neither(&out);
    let id = out.lines().next().unwrap().strip_prefix("session ").unwrap();
    let listed = solo(&["ls"]);
    assert!(listed.contains(id) && listed.contains("claude"), "{listed}");
    let said = solo(&["say", id, "again"]);
    assert!(said.contains("> again"), "{said}");
    let log = solo(&["log", id]);
    assert!(log.contains("> hello") && log.contains("> again"), "{log}");
    for text in [&listed, &said, &log] { speaks_of_neither(text); }
    let shown = frag(&["ls"]);
    assert!(String::from_utf8_lossy(&shown.stdout).contains("[solo]"), "{shown:?}");
    // The other command lists crews only.
    assert_eq!(frag(&["crew", "ls"]).stdout, b"no crews\n");
    let stopped = solo(&["stop", id]);
    assert!(stopped.contains("frag solo log"), "{stopped}");
    speaks_of_neither(&stopped);
    // With two agents the other way round. Both count as installed here; without a message neither starts.
    fs::write(root.path().join("config/frag/config.toml"), "[agents.claude]\nbinary = \"/usr/bin/false\"\n[agents.codex]\nbinary = \"/usr/bin/false\"\n").unwrap();
    let out = solo(&["new", "--agent", "codex"]);
    assert!(out.starts_with("session "), "{out}");
    assert!(solo(&["ls"]).contains("codex"));
    for args in [&["new", "--agent", "nobody"][..], &["log", "no-such-session"]] {
        assert!(!frag(&[&["solo"], args].concat()).status.success(), "{args:?}");
    }
}

#[test]
fn a_crew_without_its_agent_says_so_and_stays() {
    let root = tempfile::tempdir().unwrap();
    let crews = Crews(root.path().join("data/frag/run"));
    for dir in ["bin", "home", "config/frag", "data", "state", "cache", "work"] {
        fs::create_dir_all(root.path().join(dir)).unwrap();
    }
    // It is there when the crew is made, and ends at once.
    let agent = root.path().join("bin/my-claude");
    fs::write(&agent, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.path().join("config/frag/config.toml"), "[agents.claude]\nbinary = \"my-claude\"\n").unwrap();
    let crew = |args: &[&str]| {
        let out = frag_cmd(root.path()).arg("crew").args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(crew(&["ls"]), "no crews\n");
    let out = crew(&["new", "hello"]);
    let pids = crews.pids();
    assert_eq!(pids.len(), 1, "the crew has a process of its own");
    assert!(out.contains("> hello") && out.contains("Claude"), "{out}");
    let id = out.lines().next().unwrap().strip_prefix("crew ").unwrap();
    assert!(crew(&["ls"]).contains(id));
    fs::remove_file(&agent).unwrap();
    let said = crew(&["say", id, "again"]);
    assert!(said.contains("> again") && said.contains("my-claude"), "{said}");
    let log = crew(&["log", id]);
    assert!(log.contains("> hello") && log.contains("> again"), "{log}");
    // Its roles have `FRAG_CREW`: they may look, but they do not speak for the user.
    let as_role = |args: &[&str]| frag_cmd(root.path()).env("FRAG_CREW", id).args(args).output().unwrap();
    for args in [&["crew", "log", id][..], &["ls"], &["index"]] {
        assert!(as_role(args).status.success(), "{args:?}");
    }
    for args in [&["crew", "answer", id, "7", "once"][..], &["crew", "say", id, "more"], &["crew", "new", "x"], &["crew", "stop", id],
        &["setup"], &["rm", id], &["reopen", id], &["workspace", "rm", "eng"], &["workspace", "join", "https://x", "--workspace", "eng"], &[]] {
        let out = as_role(args);
        assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("an agent that works in frag cannot run"), "{args:?}: {out:?}");
    }
    crew(&["stop", id]);
    let out = frag_cmd(root.path()).args(["crew", "answer", id, "7", "once"]).output().unwrap();
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("no open question 7"), "{out:?}");
    assert_eq!(crews.pids(), pids, "one process for all commands");
    // SAFETY: plain syscall for a process this test started.
    unsafe { libc::kill(pids[0], libc::SIGTERM) };
    let end = Instant::now() + Duration::from_secs(10);
    while !crews.pids().is_empty() {
        assert!(Instant::now() < end, "it does not stop");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(crew(&["ls"]).contains("idle"));
    // The next message starts it again.
    assert!(crew(&["say", id, "and now?"]).contains("> and now?"));
    assert_eq!(crews.pids().len(), 1);
}

#[test]
fn setup_without_a_terminal_prints_the_plan_and_exits_1() {
    let root = tempfile::tempdir().unwrap();
    for dir in ["bin", "home/.codex", "config/frag", "data", "state", "cache", "work"] {
        fs::create_dir_all(root.path().join(dir)).unwrap();
    }
    let config = root.path().join("home/.codex/config.toml");
    fs::write(&config, "model = \"gpt-6\"\n").unwrap();
    // Without a list of its own frag offers the agents it finds; this one is never started.
    fs::copy("/usr/bin/true", root.path().join("bin/codex")).unwrap();
    let before = tree_fingerprint(root.path());
    let out = frag_cmd(root.path()).arg("setup").output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("~/.codex/config.toml") && stdout.contains("+ [mcp_servers.frag]"), "{stdout}");
    assert!(stderr.contains("nothing was written"), "{stderr}");
    assert_eq!(tree_fingerprint(root.path()), before);

    // Nothing to undo is no error.
    let out = frag_cmd(root.path()).args(["setup", "--undo"]).output().unwrap();
    assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("nothing to undo"), "{out:?}");
    assert_eq!(tree_fingerprint(root.path()), before);
}

#[test]
fn no_code_path_writes_agent_configs() {
    let root = tempfile::tempdir().unwrap();
    for dir in ["bin", "home", "config/frag", "data", "state", "cache", "work", "server-init"] {
        fs::create_dir_all(root.path().join(dir)).unwrap();
    }
    let home = root.path().join("home");

    // Seed all four native agent config trees plus ~/.claude.json.
    fs::create_dir_all(home.join(".claude/skills/s1")).unwrap();
    fs::create_dir_all(home.join(".claude/agents")).unwrap();
    fs::write(home.join(".claude/settings.json"), r#"{"theme":"dark","permissions":{"allow":["Read"]}}"#).unwrap();
    fs::write(home.join(".claude/CLAUDE.md"), "# User Claude rules\n").unwrap();
    fs::write(home.join(".claude/skills/s1/SKILL.md"), "---\nname: s1\ndescription: Skill 1\n---\n").unwrap();
    fs::write(home.join(".claude/agents/rev.md"), "# Reviewer\n").unwrap();
    fs::write(home.join(".claude.json"), r#"{"mcpServers":{"user":{"command":"echo"}}}"#).unwrap();

    fs::create_dir_all(home.join(".codex/skills/s2")).unwrap();
    fs::write(home.join(".codex/config.toml"), "model = \"gpt-5\"\n[mcp_servers.user]\ncommand = \"echo\"\n").unwrap();
    fs::write(home.join(".codex/hooks.json"), r#"{"hooks":{}}"#).unwrap();
    fs::write(home.join(".codex/AGENTS.md"), "# User Codex rules\n").unwrap();
    fs::write(home.join(".codex/skills/s2/SKILL.md"), "---\nname: s2\ndescription: Skill 2\n---\n").unwrap();

    fs::create_dir_all(home.join(".gemini/config")).unwrap();
    fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
    fs::write(home.join(".gemini/AGENTS.md"), "# User Agy rules\n").unwrap();
    fs::write(home.join(".gemini/GEMINI.md"), "# User Gemini rules\n").unwrap();
    fs::write(home.join(".gemini/config/mcp_config.json"), r#"{"mcpServers":{"user":{"command":"echo"}}}"#).unwrap();
    fs::write(home.join(".gemini/antigravity-cli/settings.json"), r#"{"model":"gemini-3"}"#).unwrap();

    fs::create_dir_all(home.join(".agents/skills/shared")).unwrap();
    fs::create_dir_all(home.join(".agents/memory")).unwrap();
    fs::write(home.join(".agents/AGENTS.md"), "# Shared rules\n").unwrap();
    fs::write(home.join(".agents/skills/shared/SKILL.md"), "---\nname: shared\ndescription: Shared\n---\n").unwrap();
    fs::write(home.join(".agents/memory/MEMORY.md"), "# Shared memory\n").unwrap();

    // Stub agent binaries so no real agent is ever started.
    let mut cfg = "[frag]\nagents = [\"claude\", \"codex\", \"agy\"]\n".to_string();
    for agent in ["claude", "codex", "agy"] {
        let stub = root.path().join("bin").join(agent);
        fs::write(&stub, format!("#!/bin/sh\necho '{agent} 0.0.0-stub'\n")).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
        cfg.push_str(&format!("[agents.{agent}]\nbinary = {:?}\n", stub));
    }
    fs::write(root.path().join("config/frag/config.toml"), cfg).unwrap();

    // A session older than the database, for `import`.
    let older = "00000000-0000-4000-8000-000000000001";
    let transcript = home.join(format!(".claude/projects/w/{older}.jsonl"));
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(&transcript, concat!(
        r#"{"type":"user","message":{"role":"user","content":"hello"},"uuid":"u1","#,
        r#""timestamp":"2026-10-02T14:57:31.694Z","cwd":"/w"}"#, "\n")).unwrap();
    fs::File::options().append(true).open(&transcript).unwrap()
        .set_modified(std::time::UNIX_EPOCH).unwrap();

    let tracked = [
        home.join(".claude"),
        home.join(".claude.json"),
        home.join(".codex"),
        home.join(".gemini"),
        home.join(".agents"),
    ];
    let before: Vec<_> = tracked.iter().map(|p| tree_fingerprint(p)).collect();

    // Every non-interactive CLI command a temporary home allows.
    let server_dir = root.path().join("server-init").to_string_lossy().into_owned();
    let ok_commands: Vec<Vec<&str>> = vec![
        vec!["--help"],
        vec!["--version"],
        vec!["crew", "new"],
        vec!["crew", "ls"],
        vec!["setup", "--undo"],
        vec!["index"],
        vec!["index", "--full"],
        vec!["ls"],
        vec!["ls", "--all", "--json"],
        vec!["search", "hello"],
        vec!["search", "hello", "--all", "--json"],
        vec!["usage", "--json"],
        vec!["doctor"],
        vec!["doctor", "--protected"],
        vec!["memory", "reindex"],
        vec!["memory", "stats"],
        vec!["memory", "ls", "--json"],
        vec!["memory", "search", "foo", "--json"],
        vec!["memory", "topics"],
        vec!["memory", "sweep"],
        vec!["memory", "capture", "--dry-run", "--quiet"],
        vec!["memory", "consolidate", "--dry-run"],
        vec!["workspace", "ls"],
        vec!["server", "init", "--dir", &server_dir],
        // Its stdin is at its end at once.
        vec!["mcp"],
        vec!["import", "--list"],
        vec!["import", older],
    ];
    for args in &ok_commands {
        let out = frag_cmd(root.path()).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "command `frag {}` failed: stdout={} stderr={}",
            args.join(" "),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    // Without a terminal nobody can say yes to setup.
    assert_eq!(frag_cmd(root.path()).arg("setup").output().unwrap().status.code(), Some(1));

    // Removed commands must be rejected and still must not touch any agent config.
    for removed in [
        &["render"][..],
        &["login"][..],
        &["login", "claude"][..],
        &["claude", "--version"][..],
        &["codex", "--version"][..],
        &["agy", "--version"][..],
    ] {
        let out = frag_cmd(root.path()).args(removed).output().unwrap();
        assert!(!out.status.success(), "removed command `frag {}` unexpectedly succeeded", removed.join(" "));
    }

    let after: Vec<_> = tracked.iter().map(|p| tree_fingerprint(p)).collect();
    for (path, (b, a)) in tracked.iter().zip(before.iter().zip(after.iter())) {
        assert_eq!(b, a, "agent config tree changed: {}", path.display());
    }
}

#[test]
#[cfg(target_os = "linux")]
fn suspend_requires_job_control_and_restores_mouse() {
    let root = tempfile::tempdir().unwrap();
    let output = support::isolated("/usr/bin/python3", root.path(), root.path()).args(["-B", "-c", r#"
import os, pathlib, pty, select, signal, sys, termios, time

frag, root = sys.argv[1:]
root = pathlib.Path(root)
config = root / 'config' / 'frag'
config.mkdir(parents=True)
(config / 'config.toml').write_text('[frag]\nconfigured = true\nagents = []\n')
env = dict(os.environ, TERM='xterm-256color', NO_COLOR='1', FRAG_BIN=frag,
           PS1='ready> ', HISTFILE='/dev/null')

def expect(marker):
    global data
    deadline = time.monotonic() + 6
    while marker not in data:
        remaining = deadline - time.monotonic()
        assert remaining > 0 and select.select([fd], [], [], remaining)[0], (mode, marker)
        chunk = os.read(fd, 65536)
        if b'\x1b[6n' in data[-3:] + chunk:
            os.write(fd, b'\x1b[1;1R')
        data += chunk
    data = data.split(marker, 1)[1]

for mode, argv in [('direct', [frag]), ('sh', ['/bin/sh', '-c', '"$FRAG_BIN"; exit $?']),
                   ('interactive', ['/bin/bash', '--noprofile', '--norc', '-i']),
                   ('wrapped', ['/bin/bash', '--noprofile', '--norc', '-i'])]:
    data = b''
    pid, fd = pty.fork()
    if not pid:
        os.chdir(root)
        os.execvpe(argv[0], argv, env)
    try:
        termios.tcsetwinsize(fd, (30, 120))
        interactive = mode in ('interactive', 'wrapped')
        if interactive:
            expect(b'ready> ')
            command = b'"$FRAG_BIN"' if mode == 'interactive' else b"""/bin/sh -c '"$FRAG_BIN"; exit $?'"""
            os.write(fd, command + b'\n')
        expect(b'\x1b[?1002h')
        os.write(fd, b'\x1a')
        expect(b'\x1b[?1002l')
        if interactive:
            expect(b'ready> ')
            assert os.tcgetpgrp(fd) == pid
            os.write(fd, b'fg\n')
        expect(b'\x1b[?1002h')
        os.write(fd, b'q')
        expect(b'\x1b[?1002l')
        if interactive:
            expect(b'ready> ')
            os.write(fd, b'exit\n')
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            child, status = os.waitpid(pid, os.WNOHANG)
            if child:
                pid = None
                assert status == 0, mode
                break
            time.sleep(.02)
        assert pid is None, mode
    finally:
        if pid:
            group = os.tcgetpgrp(fd)
            if group > 0:
                os.killpg(group, signal.SIGCONT)
            os.kill(pid, signal.SIGHUP)
        os.close(fd)
        if pid:
            os.waitpid(pid, 0)
"#, env!("CARGO_BIN_EXE_frag")]).arg(root.path()).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn import_brings_one_older_session() {
    use std::fs::{File, FileTimes};
    use std::time::{Duration, UNIX_EPOCH};

    let root = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = frag_cmd(root.path()).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let work = root.path().join("work");
    fs::create_dir(&work).unwrap();
    let proj = root.path().join("home/.claude/projects/work");
    fs::create_dir_all(&proj).unwrap();
    let first = "00000000-0000-4000-8000-000000000001";
    let second = "00000000-0000-4000-8000-000000000002";
    let other = "00000000-0000-4000-8000-000000000003";
    for (id, cwd, prompt, ts) in [
        (first, work.as_path(), "First prompt", 10),
        (second, work.as_path(), "Second prompt", 20),
        (other, root.path(), "Other folder", 30),
    ] {
        let path = proj.join(format!("{id}.jsonl"));
        let item = serde_json::json!({"type":"user","uuid":id,"cwd":cwd,
            "message":{"role":"user","content":format!("{prompt}\nsecond line")}});
        fs::write(&path, format!("{item}\n")).unwrap();
        File::open(path).unwrap().set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(ts))).unwrap();
    }
    assert!(run(&["import"]).contains("Usage: frag import"));
    assert!(run(&["ls", "--all", "--json"]).trim() == "[]");
    let list = run(&["import", "--list"]);
    assert!(list.find(second).unwrap() < list.find(first).unwrap(), "{list}");
    assert!(list.contains("claude") && list.contains("First prompt") && !list.contains("second line"));
    assert!(!list.contains(other), "{list}");
    assert!(run(&["import", "--list", "--all"]).contains(other));
    run(&["import", "--agent", "claude", first]);
    run(&["index", "--full"]);
    let sessions: serde_json::Value = serde_json::from_str(&run(&["ls", "--all", "--json"])).unwrap();
    let sessions = sessions.as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert!(sessions[0]["title"].as_str().unwrap().starts_with("First prompt"));
}

#[test]
fn paginated_codex_threads_are_reported() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("work")).unwrap();
    let config = root.path().join("config/frag");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("config.toml"), "[agents.claude]\nbinary='/bin/false'\n[agents.codex]\nbinary='/bin/false'\n[agents.agy]\nbinary='/bin/false'\n").unwrap();
    let sessions = root.path().join("home/.codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let id = "00000000-0000-4000-8000-000000000001";
    let doc = frag_cmd(root.path()).arg("doctor").output().unwrap();
    assert!(doc.status.success(), "{doc:?}");
    let rollout = sessions.join(format!("rollout-2026-12-02T12-28-43-{id}.jsonl"));
    fs::write(&rollout, format!("{}\n", serde_json::json!({"type":"session_meta",
        "payload":{"id":id,"cwd":"/w","history_mode":"paginated"}}))).unwrap();
    let doctor = frag_cmd(root.path()).arg("doctor").output().unwrap();
    let text = String::from_utf8(doctor.stdout).unwrap();
    assert!(text.contains(id) && text.contains("not readable yet"), "{text}");
    let ls = frag_cmd(root.path()).args(["ls", "--all", "--json"]).output().unwrap();
    assert_eq!(String::from_utf8(ls.stdout).unwrap().trim(), "[]");
}

/// The agents start this server with every session of theirs, also where frag never ran.
#[test]
fn server_starts_without_session_or_database() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let root = tempfile::tempdir().unwrap();
    for dir in ["bin", "home", "config", "data", "state", "cache", "runtime", "work"] {
        fs::create_dir_all(root.path().join(dir)).unwrap();
    }
    let before = tree_fingerprint(root.path());

    let mut fastest = Duration::MAX;
    for _ in 0..5 {
        let start = Instant::now();
        let mut child = frag_cmd(root.path())
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-06-18"}}}}"#).unwrap();
        let reply = lines.next().unwrap().unwrap();
        fastest = fastest.min(start.elapsed());
        assert!(reply.contains(r#""name":"frag""#), "{reply}");
        drop(stdin);
        assert!(child.wait().unwrap().success());
    }
    // The fastest of five: a busy machine is not a slow server.
    assert!(fastest < Duration::from_millis(200), "{fastest:?}");
    let created: Vec<String> = tree_fingerprint(root.path()).into_keys().filter(|p| !before.contains_key(p)).collect();
    assert!(created.iter().all(|p| p == "data/frag" || p.starts_with("data/frag/")), "{created:?}");

    // The first call that needs the store makes it.
    let mut child = frag_cmd(root.path()).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    writeln!(child.stdin.take().unwrap(), r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"history_search","arguments":{{}}}}}}"#).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("no sessions"), "{out:?}");
    assert_eq!(fs::metadata(root.path().join("data/frag")).unwrap().permissions().mode() & 0o777, 0o700);
}
