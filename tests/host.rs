use frag::host::proto::{ClientMsg, FrameReader, HostMsg};
use frag::host::{HostKind, list};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod support;

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn frag_host_agent_runs_a_command_line_in_a_terminal() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().canonicalize().unwrap();
    let dir = home.join("run");
    std::fs::create_dir_all(home.join("data/frag")).unwrap();
    std::fs::create_dir(&dir).unwrap();
    let mut host = KillOnDrop(frag(&home)
        .args(["host", "--id", "h1", "--dir"]).arg(&dir)
        .args(["agent", "--link", "9c1e44d0", "--rows", "30", "--cols", "100", "--"])
        .args(["/bin/sh", "-c", "/bin/stty size; pwd; read -r line; exit 5"])
        .stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap());
    let end = Instant::now() + Duration::from_secs(10);
    let info = loop {
        if let Some(info) = list(&dir).pop() {
            break info;
        }
        assert!(Instant::now() < end && host.0.try_wait().unwrap().is_none(), "no state file");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!((info.kind, info.pid, info.cwd.as_path()), (HostKind::Agent, host.0.id() as i32, home.as_path()));
    assert_eq!((info.title.as_str(), info.link.as_deref(), info.session, info.agent), ("", Some("9c1e44d0"), None, None));

    let stream = UnixStream::connect(dir.join("h1.sock")).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let send = |msg: ClientMsg| {
        let mut frame = Vec::new();
        msg.encode(&mut frame);
        (&stream).write_all(&frame).unwrap();
    };
    send(ClientMsg::Attach { rows: 30, cols: 100 });
    send(ClientMsg::Input(b"\r".to_vec()));
    let mut reader = FrameReader::default();
    let mut shown = Vec::new();
    let mut buf = [0; 4096];
    let code = 'read: loop {
        let n = (&stream).read(&mut buf).unwrap();
        assert!(n > 0, "closed without an exit code: {:?}", String::from_utf8_lossy(&shown));
        reader.push(&buf[..n]);
        while let Some((kind, payload)) = reader.frame().unwrap() {
            match HostMsg::decode(kind, payload).unwrap() {
                HostMsg::Screen(bytes) | HostMsg::Output(bytes) => shown.extend(bytes),
                HostMsg::Exit(code, _) => {
                    send(ClientMsg::ExitSeen);
                    break 'read code;
                }
                _ => {}
            }
        }
    };
    let shown = String::from_utf8_lossy(&shown);
    assert_eq!(code, Some(5));
    assert!(shown.contains("30 100") && shown.contains(home.to_str().unwrap()), "{shown:?}");
    assert!(host.0.wait().unwrap().success());
    assert!(std::fs::read_dir(&dir).unwrap().all(|e| e.unwrap().file_name() == "h1.lock"));
}

/// `frag` with a home of its own and only stubs on PATH.
fn frag(home: &Path) -> Command {
    let mut cmd = support::isolated(env!("CARGO_BIN_EXE_frag"), home, home);
    cmd.current_dir(home).env("TERM", "xterm-256color").env("HERDR_PANE_ID", "w1:p9");
    cmd
}

#[test]
fn host_tests_use_only_fixture_homes_and_programs() {
    let home = tempfile::tempdir().unwrap();
    let command = frag(home.path());
    let env: std::collections::BTreeMap<_, _> = command.get_envs().collect();
    for (name, dir) in [("CLAUDE_CONFIG_DIR", ".claude"), ("CODEX_HOME", ".codex"),
        ("PATH", "bin"), ("XDG_RUNTIME_DIR", "runtime")] {
        assert_eq!(env.get(std::ffi::OsStr::new(name)).copied().flatten(),
            Some(home.path().join(dir).as_os_str()), "{name}");
    }
}

/// A terminal for a child: the test holds the master end.
struct Pty {
    master: std::fs::File,
    shown: Vec<u8>,
}

impl Pty {
    fn spawn(mut cmd: Command) -> (Pty, KillOnDrop) {
        let (mut master, mut slave) = (0, 0);
        let mut size = libc::winsize { ws_row: 30, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: both descriptors are written before they are used; the size is read only.
        assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &raw mut size) }, 0);
        // SAFETY: the descriptors are open and owned by nobody else.
        let (master, slave) = unsafe { (std::fs::File::from_raw_fd(master), std::fs::File::from_raw_fd(slave)) };
        cmd.stdin(slave.try_clone().unwrap()).stdout(slave.try_clone().unwrap()).stderr(slave);
        // SAFETY: `setsid` and `ioctl` are async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        (Pty { master, shown: Vec::new() }, KillOnDrop(cmd.spawn().unwrap()))
    }

    /// Reads until `text` has appeared.
    fn shows(&mut self, text: &str) {
        let end = Instant::now() + Duration::from_secs(10);
        let mut buf = [0; 4096];
        while !String::from_utf8_lossy(&self.shown).contains(text) {
            let mut fds = [libc::pollfd { fd: self.master.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
            // SAFETY: one valid entry.
            unsafe { libc::poll(fds.as_mut_ptr(), 1, 100) };
            if fds[0].revents != 0 {
                let n = self.master.read(&mut buf).unwrap_or(0);
                self.shown.extend_from_slice(&buf[..n]);
                if n == 0 {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            assert!(Instant::now() < end, "no {text:?} in {:?}", String::from_utf8_lossy(&self.shown));
        }
    }
}

/// Ends the hosts a test left, also when it fails.
struct StopHosts(PathBuf);

impl Drop for StopHosts {
    fn drop(&mut self) {
        for host in list(&self.0) {
            let _ = frag::host::stop(&self.0, &host);
            // SAFETY: a host of this test, checked to be alive just now.
            if host.alive() {
                unsafe { libc::kill(host.pid, libc::SIGTERM) };
            }
        }
    }
}

#[test]
fn frag_open_starts_the_agent_in_a_host_and_attaches_again() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().canonicalize().unwrap();
    let dir = home.join("data/frag/run");
    for folder in ["bin", "runtime", "data", "config"] {
        std::fs::create_dir_all(home.join(folder)).unwrap();
    }
    let stub = home.join("bin/claude");
    std::fs::write(&stub, "#!/bin/sh\necho stub-runs pane=${HERDR_PANE_ID:-none}\n/bin/mkdir -p \"$CLAUDE_CONFIG_DIR/projects/w\"\nprintf '{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"%s\",\"cwd\":\"%s\",\"timestamp\":\"2030-01-01T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\\n' \"$2\" \"$PWD\" > \"$CLAUDE_CONFIG_DIR/projects/w/$2.jsonl\"\nwhile read -r line; do [ \"$line\" = end ] && exit 3; echo \"got $line\"; done\n").unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _stop = StopHosts(dir.clone());

    let mut open = frag(&home);
    open.args(["open", "--agent", "claude"]);
    let (mut term, mut child) = Pty::spawn(open);
    term.shows("stub-runs pane=none");
    let host = list(&dir).pop().expect("no host");
    assert_eq!((host.agent.map(|a| a.name()), host.title.as_str()), (Some("Claude"), "new Claude session"));
    assert!(host.native.is_some());
    term.master.write_all(b"\x1d").unwrap();
    term.shows("Claude goes on in the background");
    assert!(child.0.wait().unwrap().success());
    assert!(host.alive(), "the agent went with frag");

    // A logout takes the runtime folder. A second window finds the same host all the same and attaches to it.
    std::fs::remove_dir_all(home.join("runtime")).unwrap();
    assert!(frag(&home).arg("ls").output().unwrap().status.success());
    let db = rusqlite::Connection::open(home.join("data/frag/frag.db")).unwrap();
    let sid: String = db.query_row("SELECT session_id FROM segments WHERE native_id=?1", [&host.native], |r| r.get(0)).unwrap();
    drop(db);
    let mut again = frag(&home);
    again.args(["open", &sid, "--agent", "claude"]);
    let (mut term, mut child) = Pty::spawn(again);
    term.shows("stub-runs");
    assert_eq!(list(&dir).iter().map(|h| h.id.as_str()).collect::<Vec<_>>(), [host.id.as_str()]);
    term.master.write_all(b"again\r").unwrap();
    term.shows("got again");
    term.master.write_all(b"\x1d").unwrap();
    term.shows("Claude goes on in the background");
    assert!(child.0.wait().unwrap().success());

    // The stop of a host is what `x` in the list does.
    frag::host::stop(&dir, &host).unwrap();
    assert!(!host.alive() && list(&dir).is_empty());
}

#[test]
fn frag_open_reports_an_immediate_agent_failure() {
    let home = tempfile::tempdir().unwrap();
    for folder in ["bin", "runtime", "data", "config"] {
        std::fs::create_dir_all(home.path().join(folder)).unwrap();
    }
    let stub = home.path().join("bin/claude");
    std::fs::write(&stub, "#!/bin/sh\nprintf '\\033[31mstub refused: missing credentials\\033[0m\\n'\nexit 37\n").unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _stop = StopHosts(home.path().join("data/frag/run"));
    let mut open = frag(home.path());
    open.args(["open", "--agent", "claude"]);
    let (mut term, mut child) = Pty::spawn(open);
    term.shows("exit code 37");
    assert!(!child.0.wait().unwrap().success());
    let shown = String::from_utf8_lossy(&term.shown);
    let status = shown.rsplit_once("exit code 37").unwrap().1;
    assert!(status.contains("stub refused: missing credentials"), "{shown:?}");
}

#[test]
#[cfg_attr(target_os = "macos", ignore = "hangs on macOS, the reason is not known yet")]
fn a_late_reply_of_the_terminal_stays_off_the_agents_keys() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().canonicalize().unwrap();
    for folder in ["bin", "runtime", "data", "config"] {
        std::fs::create_dir_all(home.join(folder)).unwrap();
    }
    let stub = home.join("bin/claude");
    std::fs::write(&stub, "#!/bin/sh\necho stub-runs\nread -r line\nprintf '%s' \"$line\" >\"$HOME/part\"\n/bin/mv \"$HOME/part\" \"$HOME/typed\"\nexec /bin/sleep 60\n").unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _stop = StopHosts(home.join("data/frag/run"));
    let mut open = frag(&home);
    open.args(["open", "--agent", "claude"]);
    let (mut term, _child) = Pty::spawn(open);
    term.shows("\x1b[c");
    // Typed while frag waits for the terminal, which answers only after that wait.
    term.master.write_all(b"hi").unwrap();
    term.shows("stub-runs");
    term.master.write_all(b"\x1b]11;rgb:1212/3434/5656\x07\x1b[?62c").unwrap();
    term.master.write_all(b"!\r").unwrap();
    let typed = home.join("typed");
    let end = Instant::now() + Duration::from_secs(10);
    while !typed.exists() {
        assert!(Instant::now() < end, "the agent read nothing");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(std::fs::read_to_string(typed).unwrap(), "hi!");
}

#[test]
fn the_agent_learns_the_colors_of_the_users_terminal_at_once() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().canonicalize().unwrap();
    for folder in ["bin", "runtime", "data", "config"] {
        std::fs::create_dir_all(home.join(folder)).unwrap();
    }
    // Asks in its first moment, as agents do.
    let stub = home.join("bin/claude");
    std::fs::write(&stub, "#!/bin/sh\n/bin/stty raw -echo\nprintf '\\033]11;?\\007'\n/bin/dd bs=1 count=25 of=\"$HOME/part\" 2>/dev/null\n/bin/mv \"$HOME/part\" \"$HOME/answer\"\nprintf answered\nexec /bin/sleep 60\n").unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _stop = StopHosts(home.join("data/frag/run"));
    let mut open = frag(&home);
    open.env("TERM", "xterm-256color").args(["open", "--agent", "claude"]);
    let (mut term, _child) = Pty::spawn(open);
    term.shows("\x1b]11;?");
    term.master.write_all(b"\x1b]11;rgb:efef/f1f1/f5f5\x1b\\\x1b[?62c").unwrap();
    term.shows("answered");
    assert_eq!(std::fs::read(home.join("answer")).unwrap(), b"\x1b]11;rgb:efef/f1f1/f5f5\x1b\\");
}

#[test]
fn the_window_asks_for_the_colors_and_keeps_the_answer_off_its_keys() {
    let home = tempfile::tempdir().unwrap();
    for folder in ["bin", "runtime", "data", "config"] {
        std::fs::create_dir_all(home.path().join(folder)).unwrap();
    }
    let mut cmd = frag(home.path());
    cmd.env("TERM", "xterm-256color");
    let (mut term, mut child) = Pty::spawn(cmd);
    term.shows("\x1b]11;?");
    term.master.write_all(b"\x1b]11;rgb:efef/f1f1/f5f5\x1b\\\x1b[?62c").unwrap();
    term.shows("Quit");
    term.master.write_all(b"q").unwrap();
    term.shows("\x1b[?1049l");
    assert!(child.0.wait().unwrap().success());
}

#[test]
fn crew_commands_say_that_crews_are_off() {
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = frag(home.path()).args(args).stdin(std::process::Stdio::null()).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
    };
    let config = home.path().join("config/frag/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    // Any program does: nothing is said to it.
    std::fs::write(&config, "[agents.claude]\nbinary = \"/bin/sh\"\n").unwrap();
    let (made, out) = run(&["crew", "new"]);
    let id = out.lines().find_map(|line| line.strip_prefix("crew ")).unwrap_or_else(|| panic!("{out}")).to_owned();
    assert!(made, "{out}");
    std::fs::write(&config, "[frag]\ncrew = false\n").unwrap();
    for args in [&["crew", "new"][..], &["crew", "new", "go"], &["crew", "open", &id], &["crew", "say", &id, "go"], &["crew", "answer", &id, "1", "once"]] {
        let (ok, out) = run(args);
        assert!(!ok && out.contains("crews are off; turn them on in Settings, Crew") && out.trim().lines().count() == 1, "{args:?}: {out}");
    }
    for args in [&["crew", "ls"][..], &["crew", "log", &id], &["crew", "stop", &id]] {
        let (ok, out) = run(args);
        assert!(ok, "{args:?}: {out}");
    }
}
