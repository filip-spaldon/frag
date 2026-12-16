//! A JSON-lines child process over stdio, shared by the real drivers.

use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// One stdout line at most; a longer one becomes an error item.
pub const MAX_LINE: usize = 4 << 20;
/// Stderr kept for error messages (the tail).
const MAX_STDERR: usize = 64 << 10;
/// Parsed lines queued between the reader and the driver.
const QUEUE: usize = 1024;
/// How long a child that closed stdout may keep running before its group is killed.
const FINISH_GRACE: Duration = Duration::from_millis(500);

#[derive(Clone, Debug)]
pub enum Item {
    Json(Value),
    /// A line that could not be used: oversized or not JSON. The text is cut short.
    Bad(String),
    /// The child exited and stdout is closed. Sent once, last.
    Exited { code: Option<i32>, signal: Option<i32>, stderr: String },
}

pub struct JsonChild {
    child: Child,
    group: libc::pid_t,
    stdin: Option<ChildStdin>,
    rx: Receiver<Item>,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    reader: Option<JoinHandle<()>>,
    reaped: bool,
}

fn kill_group(group: libc::pid_t) {
    // SAFETY: kill(2) only sends a signal; a negative pid names the group the child leads.
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
}

fn clip(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(200)]);
    text.into_owned()
}

/// Sends the parsed lines of `out`. A line over `MAX_LINE` is skipped to its end in bounded memory.
fn read_json(out: impl Read, tx: &SyncSender<Item>) {
    let mut r = BufReader::new(out);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match (&mut r).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let item = if buf.last() != Some(&b'\n') && buf.len() > MAX_LINE {
            let head = clip(&buf);
            let mut skip = Vec::new();
            loop {
                skip.clear();
                match (&mut r).take(MAX_LINE as u64).read_until(b'\n', &mut skip) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if skip.last() == Some(&b'\n') => break,
                    Ok(_) => {}
                }
            }
            Item::Bad(format!("line over {MAX_LINE} bytes: {head}"))
        } else {
            while buf.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                buf.pop();
            }
            if buf.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match serde_json::from_slice(&buf) {
                Ok(value) => Item::Json(value),
                Err(error) => Item::Bad(format!("not JSON ({error}): {}", clip(&buf))),
            }
        };
        if tx.send(item).is_err() {
            break;
        }
    }
}

impl JsonChild {
    pub fn spawn(command: &mut Command) -> Result<Self> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
        let mut child = command.spawn().with_context(|| format!("starting {:?}", command.get_program()))?;
        let group = child.id() as libc::pid_t;
        let stdin = child.stdin.take();
        let out = child.stdout.take().context("child stdout missing")?;
        let mut err = child.stderr.take().context("child stderr missing")?;
        let stderr = Arc::new(Mutex::new(VecDeque::new()));
        let ring = Arc::clone(&stderr);
        // Not joined: a process that left the group could hold the pipe open.
        thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = err.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let mut ring = ring.lock().unwrap_or_else(|e| e.into_inner());
                ring.extend(&chunk[..n]);
                let extra = ring.len().saturating_sub(MAX_STDERR);
                ring.drain(..extra);
            }
        });
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let reader = thread::spawn(move || read_json(out, &tx));
        Ok(Self { child, group, stdin, rx, stderr, reader: Some(reader), reaped: false })
    }

    #[cfg(test)]
    pub fn pid(&self) -> u32 { self.child.id() }

    pub fn ensure_running(&mut self) -> Result<()> {
        anyhow::ensure!(self.child.try_wait()?.is_none(), "agent process ended before the reply");
        Ok(())
    }

    /// Writes one JSON value and a newline to the child.
    pub fn send(&mut self, value: &Value) -> Result<()> {
        let stdin = self.stdin.as_mut().context("child stdin is closed")?;
        let mut line = serde_json::to_vec(value)?;
        line.push(b'\n');
        stdin.write_all(&line).and_then(|()| stdin.flush()).with_context(|| format!("writing to child: {}", self.stderr_tail()))
    }

    pub fn close_stdin(&mut self) { self.stdin = None; }

    /// The last stderr bytes, lossy, trimmed.
    pub fn stderr_tail(&self) -> String {
        let ring = self.stderr.lock().unwrap_or_else(|e| e.into_inner());
        let bytes: Vec<u8> = ring.iter().copied().collect();
        String::from_utf8_lossy(&bytes).trim().to_owned()
    }

    /// Reaps the child and reports its exit. A child that closed stdout but runs on gets a short
    /// grace, then its group is killed.
    fn finish(&mut self) -> Item {
        let end = Instant::now() + FINISH_GRACE;
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < end => thread::sleep(Duration::from_millis(10)),
                Ok(None) | Err(_) => {
                    kill_group(self.group);
                    break self.child.wait().ok();
                }
            }
        };
        self.reaped = true;
        // Whatever the child started must not outlive it.
        kill_group(self.group);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        use std::os::unix::process::ExitStatusExt;
        Item::Exited {
            code: status.and_then(|s| s.code()),
            signal: status.and_then(|s| s.signal()),
            stderr: self.stderr_tail(),
        }
    }

    fn done(&mut self, item: Result<Item, ()>) -> Option<Item> {
        match item {
            Ok(item) => Some(item),
            // Stdout closed: report the exit status once, then nothing.
            Err(()) if self.reaped => None,
            Err(()) => Some(self.finish()),
        }
    }

    /// No item is ready: if the child exited while a grandchild keeps stdout open, kill the
    /// group so the reader sees EOF, then report the exit (once).
    fn check_exited(&mut self) -> Option<Item> {
        if self.reaped || !matches!(self.child.try_wait(), Ok(Some(_))) {
            return None;
        }
        kill_group(self.group);
        // The reader drains what is left and ends; never join it here, it may block on a full queue.
        let item = match self.rx.recv_timeout(Duration::from_millis(200)) {
            Ok(item) => Ok(item),
            Err(RecvTimeoutError::Timeout) => return None,
            Err(RecvTimeoutError::Disconnected) => Err(()),
        };
        self.done(item)
    }

    /// Next item if one is ready. `None` once the exit has been reported.
    pub fn try_poll(&mut self) -> Option<Item> {
        let item = match self.rx.try_recv() {
            Ok(item) => Ok(item),
            Err(TryRecvError::Empty) => return self.check_exited(),
            Err(TryRecvError::Disconnected) => Err(()),
        };
        self.done(item)
    }

    /// Like `try_poll`, waiting up to `timeout` for an item.
    pub fn poll_timeout(&mut self, timeout: Duration) -> Option<Item> {
        let end = Instant::now() + timeout;
        loop {
            // Short slices: a child that exited behind a held-open stdout is noticed between them.
            let slice = end.saturating_duration_since(Instant::now()).min(Duration::from_millis(50));
            let item = match self.rx.recv_timeout(slice) {
                Ok(item) => Ok(item),
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(item) = self.check_exited() {
                        return Some(item);
                    }
                    if Instant::now() >= end {
                        return None;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => Err(()),
            };
            return self.done(item);
        }
    }

    /// Closes stdin, gives the child `grace` to exit, then kills its whole group.
    pub fn shutdown(&mut self, grace: Duration) -> Result<()> {
        self.close_stdin();
        let end = Instant::now() + grace;
        while !self.reaped {
            match self.child.try_wait()? {
                Some(_) => break,
                None if Instant::now() >= end => break,
                None => thread::sleep(Duration::from_millis(10)),
            }
        }
        kill_group(self.group);
        if !self.reaped {
            self.child.wait()?;
            self.reaped = true;
        }
        Ok(())
    }
}

impl Drop for JsonChild {
    fn drop(&mut self) {
        if !self.reaped {
            kill_group(self.group);
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sh(script: &str) -> JsonChild {
        JsonChild::spawn(Command::new("sh").args(["-c", script])).unwrap()
    }

    fn next(child: &mut JsonChild) -> Item {
        child.poll_timeout(Duration::from_secs(5)).expect("no item within 5 s")
    }

    // `ps` instead of /proc: macOS has no /proc. A zombie counts as dead.
    fn alive(pid: &str) -> bool {
        let out = Command::new("ps").args(["-o", "stat=", "-p", pid]).output().unwrap();
        let stat = String::from_utf8_lossy(&out.stdout);
        !(stat.trim().is_empty() || stat.trim_start().starts_with('Z'))
    }

    #[test]
    fn echo_round_trip() {
        let mut child = sh("while read l; do echo \"$l\"; done");
        child.send(&json!({"a":1})).unwrap();
        child.send(&json!([1, "x"])).unwrap();
        assert!(matches!(next(&mut child), Item::Json(v) if v == json!({"a":1})));
        assert!(matches!(next(&mut child), Item::Json(v) if v == json!([1, "x"])));
        assert!(child.try_poll().is_none());
        child.close_stdin();
        assert!(matches!(next(&mut child), Item::Exited { code: Some(0), .. }));
        assert!(child.try_poll().is_none());
        assert!(child.poll_timeout(Duration::from_millis(50)).is_none());
    }

    #[test]
    fn oversized_line_is_an_error_item_and_reading_continues() {
        let mut child = sh(&format!("head -c {} /dev/zero | tr '\\0' 'x'; echo; echo '{{\"ok\":true}}'", MAX_LINE * 2 + 5));
        match next(&mut child) {
            Item::Bad(text) => assert!(text.contains("over") && text.len() < 400, "{}", text.len()),
            other => panic!("{other:?}"),
        }
        assert!(matches!(next(&mut child), Item::Json(v) if v == json!({"ok":true})));
        assert!(matches!(next(&mut child), Item::Exited { code: Some(0), .. }));
    }

    #[test]
    fn non_json_line_is_an_error_item() {
        let mut child = sh("echo hello; echo '{\"a\":2}'");
        assert!(matches!(next(&mut child), Item::Bad(text) if text.contains("hello")));
        assert!(matches!(next(&mut child), Item::Json(_)));
    }

    #[test]
    fn stderr_is_kept_bounded_and_reported_with_exit() {
        let mut child = sh("echo boom >&2; head -c 200000 /dev/zero | tr '\\0' 'e' >&2; echo tail-marker >&2; exit 3");
        let Item::Exited { code, stderr, .. } = next(&mut child) else { panic!("expected exit") };
        assert_eq!(code, Some(3));
        // The stderr thread may still be flushing; wait for the tail.
        let end = Instant::now() + Duration::from_secs(5);
        while !child.stderr_tail().ends_with("tail-marker") && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        let tail = child.stderr_tail();
        assert!(tail.ends_with("tail-marker") && tail.len() <= MAX_STDERR, "{}", tail.len());
        assert!(!tail.contains("boom"));
        assert!(stderr.len() <= MAX_STDERR);
    }

    #[test]
    fn exit_status_is_reported_once() {
        let mut child = sh("exit 7");
        assert!(matches!(next(&mut child), Item::Exited { code: Some(7), signal: None, .. }));
        assert!(child.try_poll().is_none());
        assert!(child.poll_timeout(Duration::from_millis(50)).is_none());
    }

    #[test]
    fn shutdown_kills_child_and_grandchild_that_ignore_stdin_close() {
        let mut child = sh("sleep 300 & echo $!; trap '' HUP TERM; while :; do sleep 1; done");
        let Item::Json(grandchild) = next(&mut child) else { panic!("expected pid") };
        let grandchild = grandchild.to_string();
        let pid = child.pid().to_string();
        assert!(alive(&pid) && alive(&grandchild));
        let started = Instant::now();
        child.shutdown(Duration::from_millis(200)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        let end = Instant::now() + Duration::from_secs(5);
        while (alive(&pid) || alive(&grandchild)) && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(&pid), "child survived");
        assert!(!alive(&grandchild), "grandchild survived");
    }

    #[test]
    fn drop_kills_the_group() {
        let mut child = sh("sleep 300 & echo $!; wait");
        let Item::Json(grandchild) = next(&mut child) else { panic!("expected pid") };
        let grandchild = grandchild.to_string();
        drop(child);
        let end = Instant::now() + Duration::from_secs(5);
        while alive(&grandchild) && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(&grandchild));
    }

    #[test]
    fn child_closing_stdout_but_running_is_killed_and_reported() {
        let mut child = sh("exec >&-; sleep 30");
        let started = Instant::now();
        assert!(matches!(next(&mut child), Item::Exited { signal: Some(_), .. }));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(child.try_poll().is_none());
    }

    #[test]
    fn grandchild_holding_stdout_does_not_hide_the_exit() {
        let mut child = sh("sleep 30 & exit 0");
        let started = Instant::now();
        assert!(matches!(next(&mut child), Item::Exited { code: Some(0), .. }));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(child.try_poll().is_none());
    }
}
