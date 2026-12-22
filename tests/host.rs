use frag::host::proto::{ClientMsg, FrameReader, HostMsg};
use frag::host::{HostKind, list};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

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
    let mut host = KillOnDrop(Command::new(env!("CARGO_BIN_EXE_frag"))
        .args(["host", "--id", "h1", "--dir"]).arg(&dir)
        .args(["agent", "--title", "login flow", "--link", "9c1e44d0", "--rows", "30", "--cols", "100", "--"])
        .args(["sh", "-c", "stty size; pwd; read -r line; exit 5"])
        .current_dir(&home).env("HOME", &home).env("XDG_CONFIG_HOME", home.join("config")).env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state")).env("XDG_RUNTIME_DIR", home.join("runtime"))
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
    assert_eq!((info.title.as_str(), info.link.as_deref(), info.session, info.agent), ("login flow", Some("9c1e44d0"), None, None));

    let mut stream = UnixStream::connect(dir.join("h1.sock")).unwrap();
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
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "closed without an exit code: {:?}", String::from_utf8_lossy(&shown));
        reader.push(&buf[..n]);
        while let Some((kind, payload)) = reader.frame().unwrap() {
            match HostMsg::decode(kind, payload).unwrap() {
                HostMsg::Screen(bytes) | HostMsg::Output(bytes) => shown.extend(bytes),
                HostMsg::Exit(code) => break 'read code,
                _ => {}
            }
        }
    };
    let shown = String::from_utf8_lossy(&shown);
    assert_eq!(code, Some(5));
    assert!(shown.contains("30 100") && shown.contains(home.to_str().unwrap()), "{shown:?}");
    assert!(host.0.wait().unwrap().success());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "files are left behind");
}
