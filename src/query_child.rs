//! Deadline-bound subprocess I/O for short probes.

use serde_json::Value;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_STDOUT: usize = 8 * 1024 * 1024;
const STDERR_TAIL: usize = 64 * 1024;

pub struct QueryChild {
    child: Option<Child>,
    end: Instant,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    output: Vec<u8>,
    stdout_bytes: usize,
    stdout_limit: Option<usize>,
    errors: Vec<u8>,
}

impl QueryChild {
    pub fn spawn(command: &mut Command, end: Instant) -> io::Result<Self> {
        remaining(end)?;
        let mut child = command.process_group(0)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let query = Self { stdin: child.stdin.take(), stdout: child.stdout.take(), stderr: child.stderr.take(),
            child: Some(child), end, output: Vec::new(), stdout_bytes: 0, stdout_limit: Some(MAX_STDOUT), errors: Vec::new() };
        for fd in [fd(&query.stdin), fd(&query.stdout), fd(&query.stderr)] {
            // SAFETY: Each descriptor is still owned by query. These are local pipe endpoints.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(query)
    }

    pub fn output(command: &mut Command, input: &[u8], end: Instant) -> io::Result<Output> {
        Self::output_cancellable(command, input, end, None)
    }

    pub fn output_cancellable(command: &mut Command, input: &[u8], end: Instant,
                              cancelled: Option<&AtomicBool>) -> io::Result<Output> {
        Self::output_with_limit(command, input, end, cancelled, Some(MAX_STDOUT))
    }

    pub fn output_with_limit(command: &mut Command, mut input: &[u8], end: Instant,
                                   cancelled: Option<&AtomicBool>, stdout_limit: Option<usize>) -> io::Result<Output> {
        check_cancelled(cancelled)?;
        let mut query = Self::spawn(command, end)?;
        query.stdout_limit = stdout_limit;
        while !input.is_empty() { query.pump(end, &mut input, cancelled)?; }
        query.stdin = None;
        while query.stdout.is_some() || query.stderr.is_some() {
            query.pump(end, &mut &[][..], cancelled)?;
        }
        // Observe exit without reaping: the leader's PID must stay reserved until we signal.
        let pid = query.child.as_ref().unwrap().id();
        loop {
            check_cancelled(cancelled)?;
            let left = remaining(end)?;
            match exited(pid as libc::pid_t) {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
            std::thread::sleep(left.min(Duration::from_millis(5)));
        }
        let status = query.reap()?;
        Ok(Output { status, stdout: std::mem::take(&mut query.output), stderr: std::mem::take(&mut query.errors) })
    }

    fn write(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() { self.pump(self.end, &mut bytes, None)?; }
        Ok(())
    }

    pub fn send(&mut self, frame: &Value) -> io::Result<()> {
        let mut line = frame.to_string();
        line.push('\n');
        self.write(line.as_bytes())
    }

    pub fn reply(&mut self, end: Instant, matches: impl Fn(&Value) -> bool) -> io::Result<Value> {
        let end = end.min(self.end);
        let mut checked = 0;
        loop {
            remaining(end)?;
            let end_of_frame = self.output[checked..].iter().position(|&b| b == b'\n')
                .map(|at| checked + at).or_else(|| {
                if self.stdout.is_none() { self.output.len().checked_sub(1) } else { None }
            });
            if let Some(at) = end_of_frame {
                let frame = serde_json::from_slice(&self.output[..=at]);
                self.output.drain(..=at);
                checked = 0;
                if let Ok(frame) = frame && matches(&frame) { return Ok(frame); }
            } else if self.stdout.is_none() {
                return Err(io::Error::new(ErrorKind::UnexpectedEof, "query closed its output"));
            } else {
                checked = self.output.len();
                self.pump(end, &mut &[][..], None)?;
            }
        }
    }

    /// `send` for a protocol that says the length of each frame before it.
    pub fn send_framed(&mut self, frame: &Value) -> io::Result<()> {
        let body = frame.to_string();
        self.write(format!("Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes())
    }

    pub fn reply_framed(&mut self, end: Instant, matches: impl Fn(&Value) -> bool) -> io::Result<Value> {
        let end = end.min(self.end);
        loop {
            remaining(end)?;
            let head = self.output.windows(4).position(|four| four == b"\r\n\r\n").map(|at| at + 4);
            if let Some(head) = head {
                let length = std::str::from_utf8(&self.output[..head]).ok().into_iter().flat_map(str::lines).filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length")).and_then(|(_, length)| length.trim().parse::<usize>().ok())
                    .filter(|length| *length <= MAX_STDOUT).ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "a frame without a length"))?;
                if self.output.len() >= head + length {
                    let frame = serde_json::from_slice(&self.output[head..head + length]);
                    self.output.drain(..head + length);
                    if let Ok(frame) = frame && matches(&frame) { return Ok(frame); }
                    continue;
                }
            } else if self.output.len() > STDERR_TAIL {
                return Err(io::Error::new(ErrorKind::InvalidData, "no frame in the output"));
            }
            if self.stdout.is_none() { return Err(io::Error::new(ErrorKind::UnexpectedEof, "query closed its output")); }
            self.pump(end, &mut &[][..], None)?;
        }
    }

    fn pump(&mut self, end: Instant, input: &mut &[u8], cancelled: Option<&AtomicBool>) -> io::Result<()> {
        check_cancelled(cancelled)?;
        let left = remaining(end)?;
        let poll_for = if cancelled.is_some() { left.min(Duration::from_millis(20)) } else { left };
        let mut pipes = [
            libc::pollfd { fd: fd(&self.stdout), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: fd(&self.stderr), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: if input.is_empty() { -1 } else { fd(&self.stdin) }, events: libc::POLLOUT, revents: 0 },
        ];
        // SAFETY: pipes contains valid poll descriptors or -1. poll only updates revents.
        if unsafe { libc::poll(pipes.as_mut_ptr(), pipes.len() as libc::nfds_t, poll_for.as_millis().clamp(1, i32::MAX as u128) as i32) } == -1 {
            let error = io::Error::last_os_error();
            return if error.kind() == ErrorKind::Interrupted { Ok(()) } else { Err(error) };
        }
        check_cancelled(cancelled)?;
        remaining(end)?;
        if pipes[0].revents != 0 {
            drain(&mut self.stdout, |bytes| {
                self.stdout_bytes += bytes.len();
                if self.stdout_limit.is_some_and(|limit| self.stdout_bytes > limit) {
                    return Err(io::Error::new(ErrorKind::InvalidData, "query stdout exceeds 8 MiB"));
                }
                self.output.extend_from_slice(bytes);
                Ok(())
            })?;
        }
        if pipes[1].revents != 0 {
            drain(&mut self.stderr, |bytes| {
                let excess = (self.errors.len() + bytes.len()).saturating_sub(STDERR_TAIL);
                self.errors.drain(..excess);
                self.errors.extend_from_slice(bytes);
                Ok(())
            })?;
        }
        if pipes[2].revents != 0 {
            match self.stdin.as_mut().unwrap().write(input) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => *input = &input[n..],
                Err(error) if retry(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn reap(&mut self) -> io::Result<std::process::ExitStatus> {
        let mut child = self.child.take().unwrap();
        // SAFETY: process_group(0) created this group. Its leader has not been reaped.
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL); }
        let _ = child.kill();
        child.wait()
    }
}

impl Drop for QueryChild {
    fn drop(&mut self) {
        if self.child.is_some() { let _ = self.reap(); }
    }
}

fn fd(pipe: &Option<impl AsRawFd>) -> libc::c_int { pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd) }

fn check_cancelled(cancelled: Option<&AtomicBool>) -> io::Result<()> {
    if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(io::Error::new(ErrorKind::Interrupted, "query cancelled"));
    }
    Ok(())
}

fn remaining(end: Instant) -> io::Result<Duration> {
    end.checked_duration_since(Instant::now()).ok_or_else(|| ErrorKind::TimedOut.into())
}

fn retry(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

fn drain(pipe: &mut Option<impl Read>, consume: impl FnOnce(&[u8]) -> io::Result<()>) -> io::Result<()> {
    let mut buffer = [0; 8192];
    match pipe.as_mut().unwrap().read(&mut buffer) {
        Ok(0) => *pipe = None,
        Ok(n) => consume(&buffer[..n])?,
        Err(error) if retry(&error) => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

/// True once the child has exited. It is not reaped (`WNOWAIT`), so its pid, and with it the id
/// of the group it leads, cannot go to another process before `wait`.
pub fn exited(pid: libc::pid_t) -> std::io::Result<bool> {
    // SAFETY: an all-zero siginfo_t is valid; waitid only writes into it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: plain syscall on our own child; WNOHANG returns at once.
    let r = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT | libc::WNOHANG) };
    if r == -1 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: waitid filled `info`; si_pid stays 0 while the child runs.
    Ok(unsafe { info.si_pid() } != 0)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    include!("test_process.rs");

    #[test]
    fn oversized_stdout_frames_fail_and_stderr_keeps_only_the_tail() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new("sh");
        command.current_dir(dir.path()).args(["-c", "sleep 30 & echo $! > helper; head -c 9000000 /dev/zero; wait"]);
        let end = Instant::now() + Duration::from_secs(3);
        let mut child = QueryChild::spawn(&mut command, end).unwrap();
        let error = child.reply(end, |_| true).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains("stdout exceeds 8 MiB"));
        drop(child);
        assert_process_stopped(std::fs::read_to_string(dir.path().join("helper")).unwrap().trim());

        let mut command = Command::new("python3");
        command.args(["-c", "import sys; sys.stdout.buffer.write((b'x' * 131071 + bytes([10])) * 65)"]);
        let end = Instant::now() + Duration::from_secs(3);
        let mut child = QueryChild::spawn(&mut command, end).unwrap();
        assert_eq!(child.reply(end, |_| true).unwrap_err().kind(), ErrorKind::InvalidData);

        let output = QueryChild::output(Command::new("sh").args(["-c",
            "printf discarded >&2; head -c 65536 /dev/zero >&2; printf tail >&2; printf ok"]),
            &[], Instant::now() + Duration::from_secs(3)).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"ok");
        assert_eq!(output.stderr.len(), STDERR_TAIL);
        assert!(output.stderr.starts_with(&[0]) && output.stderr.ends_with(b"tail"));
    }

    #[test]
    fn deadline_covers_pipes_held_after_the_leader_exits() {
        let dir = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let script = "sleep 30 & echo $! > helper; exit";
        let result = QueryChild::output(Command::new("sh").args(["-c", script]).current_dir(dir.path()),
            &[], start + Duration::from_millis(350));
        assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(3));
        assert_process_stopped(std::fs::read_to_string(dir.path().join("helper")).unwrap().trim());
    }

    #[test]
    fn deadline_drops_pipes_held_by_a_different_group() {
        let dir = tempfile::tempdir().unwrap();
        // The helper keeps stdout open in a group it created. It exits shortly on its own.
        let script = r#"
import os, time
if os.fork() == 0:
    os.setsid()
    open('escaped', 'w').close()
    time.sleep(1)
    open('survived', 'w').close()
os._exit(0)
"#;
        let start = Instant::now();
        let result = QueryChild::output(Command::new("python3").args(["-c", script]).current_dir(dir.path()),
            &[], start + Duration::from_millis(350));
        assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
        assert!(dir.path().join("escaped").is_file());
        assert!(!dir.path().join("survived").exists());
        let end = start + Duration::from_secs(3);
        while !dir.path().join("survived").is_file() {
            assert!(Instant::now() < end, "query cleanup harmed another process group");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
