//! Clipboard output never includes selection text in arguments or diagnostics.

use std::io::{self, Write};
use std::os::{fd::AsRawFd, unix::process::CommandExt};
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

type Output = Result<(usize, Option<String>), &'static str>;

#[derive(Default)]
pub(super) struct Clipboard {
    running: Option<JoinHandle<Output>>,
    next: Option<(String, Option<&'static str>)>,
    /// What to say once the running copy is done, instead of its length.
    said: Option<&'static str>,
    status: Option<(String, Instant)>,
}

impl Clipboard {
    pub fn copy(&mut self, text: String) { self.start(text, None); }

    pub fn copy_saying(&mut self, text: String, said: &'static str) { self.start(text, Some(said)); }

    fn start(&mut self, text: String, said: Option<&'static str>) {
        if self.running.is_some() {
            self.next = Some((text, said));
            return;
        }
        self.said = said;
        let worker = std::thread::Builder::new().name("clipboard".into()).spawn(move || {
            let text = clean(&text);
            let result = if text.is_empty() { Err("Nothing to copy") }
                else if cfg!(test) { Ok(None) }
                else { write_clipboard(&text) };
            result.map(|osc| (text.chars().count(), osc))
        });
        match worker {
            Ok(worker) => self.running = Some(worker),
            Err(_) => self.notice("Could not start clipboard worker".into()),
        }
    }

    pub fn busy(&self) -> bool { self.running.is_some() }

    pub fn poll(&mut self) {
        if self.running.as_ref().is_some_and(JoinHandle::is_finished) { self.complete(); }
    }

    pub fn shutdown(&mut self) {
        while self.running.is_some() { self.complete(); }
    }

    fn complete(&mut self) {
        let Some(worker) = self.running.take() else { return };
        let result = worker.join().unwrap_or(Err("Clipboard worker stopped"));
        if let Some((text, said)) = self.next.take() { return self.start(text, said); }
        let said = self.said.take();
        let status = result.and_then(|(count, osc)| {
            if let Some(sequence) = osc {
                let mut out = io::stdout().lock();
                out.write_all(sequence.as_bytes()).and_then(|_| out.flush()).map_err(|_| "Terminal clipboard write failed")?;
            }
            Ok(said.map_or_else(|| format!("Copied {count} characters"), str::to_owned))
        }).unwrap_or_else(String::from);
        self.notice(status);
    }

    fn notice(&mut self, status: String) {
        self.status = Some((status, Instant::now() + Duration::from_secs(2)));
    }

    pub fn status(&self) -> Option<&str> {
        self.status.as_ref().filter(|(_, until)| *until > Instant::now()).map(|(text, _)| text.as_str())
    }

    pub fn dismiss(&mut self) { self.status = None; }
}

fn clean(text: &str) -> String {
    let mut result = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let escape = match c {
            '\x1b' => chars.next(),
            '\u{90}'..='\u{9f}' => char::from_u32(c as u32 - 0x40),
            '\t' | '\n' => { result.push(c); continue; }
            _ if c.is_control() => continue,
            _ => { result.push(c); continue; }
        };
        match escape {
            Some('[') => { chars.find(|c| ('@'..='~').contains(c)); }
            Some(']' | 'P' | '^' | '_' | 'X') => {
                while let Some(ch) = chars.next() {
                    if matches!(ch, '\x07' | '\u{9c}') || (ch == '\x1b' && chars.next_if_eq(&'\\').is_some()) { break; }
                }
            }
            Some(' '..='/') => { chars.find(|c| ('0'..='~').contains(c)); }
            _ => {}
        }
    }
    result
}

fn programs(wayland: bool, x11: bool, mac: bool) -> Vec<(&'static str, &'static [&'static str])> {
    let mut commands: Vec<(&str, &[&str])> = Vec::new();
    if mac { commands.push(("pbcopy", &[])); }
    if wayland { commands.push(("wl-copy", &[])); }
    if x11 {
        commands.push(("xclip", &["-selection", "clipboard", "-in"]));
        commands.push(("xsel", &["--clipboard", "--input"]));
    }
    commands
}

// Clipboard owners can fork after reading stdin. Let the owner survive a successful exit.
fn send(command: &mut Command, text: &str, deadline: Instant) -> io::Result<()> {
    let mut child = command.process_group(0).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    let result = (|| {
        let mut input = child.stdin.take().unwrap();
        // SAFETY: the pipe stays owned by input until all writes finish.
        if unsafe { libc::fcntl(input.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let mut bytes = text.as_bytes();
        while !bytes.is_empty() {
            if Instant::now() >= deadline { return Err(io::ErrorKind::TimedOut.into()); }
            match input.write(bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => bytes = &bytes[n..],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(4)),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        drop(input);
        loop {
            if let Some(status) = child.try_wait()? { return Ok(status); }
            if Instant::now() >= deadline { return Err(io::ErrorKind::TimedOut.into()); }
            std::thread::sleep(Duration::from_millis(5));
        }
    })();
    match result {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err(io::Error::other("clipboard helper failed")),
        Err(e) => {
            // SAFETY: the unreaped child leads the private process group above.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL); }
            let _ = child.wait();
            Err(e)
        }
    }
}

enum Route { Direct, Pass, Blocked }

fn route(deadline: Instant) -> Route {
    if std::env::var_os("TMUX").is_none() { return Route::Direct; }
    let enabled = |args: &[&str]| {
        let mut cmd = Command::new("tmux");
        crate::query_child::QueryChild::output_with_limit(cmd.args(args), &[], deadline, None, Some(64))
            .is_ok_and(|r| r.status.success() && matches!(r.stdout.as_slice(), b"on\n" | b"all\n"))
    };
    if enabled(&["show-options", "-sv", "set-clipboard"]) { Route::Direct }
    else if enabled(&["show-options", "-wAv", "allow-passthrough"]) { Route::Pass }
    else { Route::Blocked }
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        text.push(ALPHABET[(a >> 2) as usize] as char);
        text.push(ALPHABET[(((a & 3) << 4) | (b >> 4)) as usize] as char);
        text.push(if chunk.len() > 1 { ALPHABET[(((b & 15) << 2) | (c >> 6)) as usize] as char } else { '=' });
        text.push(if chunk.len() > 2 { ALPHABET[(c & 63) as usize] as char } else { '=' });
    }
    text
}


fn osc(text: &str, route: Route) -> Result<String, &'static str> {
    if text.len() > 48 * 1024 { return Err("Selection too large for OSC 52 (48 KiB)"); }
    let payload = base64(text.as_bytes());
    match route {
        Route::Direct => Ok(format!("\x1b]52;c;{payload}\x07")),
        Route::Pass => Ok(format!("\x1bPtmux;\x1b\x1b]52;c;{payload}\x07\x1b\\")),
        Route::Blocked => Err("Run: tmux set -s set-clipboard on"),
    }
}

fn write_clipboard(text: &str) -> Result<Option<String>, &'static str> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let set = |key| std::env::var_os(key).is_some_and(|s| !s.is_empty());
    let mut failed = false;
    for (program, args) in programs(set("WAYLAND_DISPLAY"), set("DISPLAY"), cfg!(target_os = "macos")) {
        match send(Command::new(program).args(args), text, deadline) {
            Ok(()) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) if e.kind() == io::ErrorKind::TimedOut => return Err("Clipboard helper timed out"),
            Err(_) => failed = true,
        }
    }
    if failed { return Err("Clipboard helper failed. Check display access."); }
    osc(text, route(deadline)).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn shutdown_finishes_the_last_copy_without_system_clipboard_access() {
        let mut jobs = Clipboard::default();
        jobs.copy("first".into());
        jobs.copy("last".into());
        jobs.shutdown();
        assert_eq!(jobs.status(), Some("Copied 4 characters"));
        assert!(!jobs.busy());
    }

    #[test]
    fn strip_controls_before_copy() {
        assert_eq!(clean("a\x1b[31mred\x1b[0m\x1b]0;hidden\x07\t\x00\n🙂\r\u{9b}2K"), "ared\t\n🙂");
        assert_eq!(clean("x\x1bPtmux;hidden\x1b\\end"), "xend");
    }

    #[test]
    fn bounded_osc52_respects_tmux_policy() {
        assert_eq!(osc("abc", Route::Direct).unwrap(), "\x1b]52;c;YWJj\x07");
        assert_eq!(osc("x", Route::Pass).unwrap(), "\x1bPtmux;\x1b\x1b]52;c;eA==\x07\x1b\\");
        assert!(osc("abc", Route::Blocked).unwrap_err().contains("set-clipboard"));
        assert!(osc(&"a".repeat(50_000), Route::Direct).is_err());
    }

    #[test]
    fn helper_uses_stdin_only_and_times_out() -> std::io::Result<()> {
        let d = tempfile::tempdir()?;
        let program = d.path().join("mock");
        let run = |body: &str, ms| {
            std::fs::write(&program, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            send(Command::new(&program).current_dir(d.path()), "selected\ntext", Instant::now() + Duration::from_millis(ms))
        };
        run("test $# = 0 || exit 1\ncat > copy", 1000)?;
        assert_eq!(std::fs::read_to_string(d.path().join("copy"))?, "selected\ntext");
        assert_eq!(run("sleep 30", 80).unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(run("cat >&2; exit 1", 1000).is_err());
        assert_eq!(programs(true, true, false).iter().map(|p| p.0).collect::<Vec<_>>(), ["wl-copy", "xclip", "xsel"]);
        assert_eq!(programs(false, true, false)[0].0, "xclip");
        assert_eq!(programs(false, false, true)[0].0, "pbcopy");
        assert!(programs(false, false, false).is_empty());
        Ok(())
    }
}
