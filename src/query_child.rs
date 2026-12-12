//! Deadline-bound subprocess I/O for short probes. Crew sessions have their own transport.

use serde_json::Value;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::time::{Duration, Instant};

pub struct QueryChild {
    child: Option<Child>,
    end: Instant,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    output: Vec<u8>,
    errors: Vec<u8>,
}

impl QueryChild {
    pub fn spawn(command: &mut Command, end: Instant) -> io::Result<Self> {
        remaining(end)?;
        let mut child = command.process_group(0)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let query = Self { stdin: child.stdin.take(), stdout: child.stdout.take(), stderr: child.stderr.take(),
            child: Some(child), end, output: Vec::new(), errors: Vec::new() };
        for fd in [fd(&query.stdin), fd(&query.stdout), fd(&query.stderr)] {
            // SAFETY: Each descriptor is still owned by query. These are local pipe endpoints.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(query)
    }

    pub fn output(command: &mut Command, input: &[u8], end: Instant) -> io::Result<Output> {
        let mut query = Self::spawn(command, end)?;
        query.write(input)?;
        query.stdin = None;
        while query.stdout.is_some() || query.stderr.is_some() {
            query.pump(end, &mut &[][..])?;
        }
        // Observe exit without reaping: the leader's PID must stay reserved until we signal.
        let pid = query.child.as_ref().unwrap().id();
        loop {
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
        while !bytes.is_empty() { self.pump(self.end, &mut bytes)?; }
        Ok(())
    }

    pub fn send(&mut self, frame: &Value) -> io::Result<()> {
        let mut line = frame.to_string();
        line.push('\n');
        self.write(line.as_bytes())
    }

    pub fn reply(&mut self, end: Instant, matches: impl Fn(&Value) -> bool) -> io::Result<Value> {
        let end = end.min(self.end);
        loop {
            remaining(end)?;
            let end_of_frame = self.output.iter().position(|&b| b == b'\n').or_else(|| {
                if self.stdout.is_none() { self.output.len().checked_sub(1) } else { None }
            });
            if let Some(at) = end_of_frame {
                let frame = serde_json::from_slice(&self.output[..=at]);
                self.output.drain(..=at);
                if let Ok(frame) = frame && matches(&frame) { return Ok(frame); }
            } else if self.stdout.is_none() {
                return Err(io::Error::new(ErrorKind::UnexpectedEof, "query closed its output"));
            } else {
                self.pump(end, &mut &[][..])?;
            }
        }
    }

    fn pump(&mut self, end: Instant, input: &mut &[u8]) -> io::Result<()> {
        let left = remaining(end)?;
        let mut pipes = [
            libc::pollfd { fd: fd(&self.stdout), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: fd(&self.stderr), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: if input.is_empty() { -1 } else { fd(&self.stdin) }, events: libc::POLLOUT, revents: 0 },
        ];
        // SAFETY: pipes contains valid poll descriptors or -1. poll only updates revents.
        if unsafe { libc::poll(pipes.as_mut_ptr(), pipes.len() as libc::nfds_t, left.as_millis().clamp(1, i32::MAX as u128) as i32) } == -1 {
            let error = io::Error::last_os_error();
            return if error.kind() == ErrorKind::Interrupted { Ok(()) } else { Err(error) };
        }
        remaining(end)?;
        if pipes[0].revents != 0 { drain(&mut self.stdout, &mut self.output)?; }
        if pipes[1].revents != 0 { drain(&mut self.stderr, &mut self.errors)?; }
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

fn remaining(end: Instant) -> io::Result<Duration> {
    end.checked_duration_since(Instant::now()).ok_or_else(|| ErrorKind::TimedOut.into())
}

fn retry(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

fn drain(pipe: &mut Option<impl Read>, output: &mut Vec<u8>) -> io::Result<()> {
    let mut buffer = [0; 8192];
    match pipe.as_mut().unwrap().read(&mut buffer) {
        Ok(0) => *pipe = None,
        Ok(n) => output.extend_from_slice(&buffer[..n]),
        Err(error) if retry(&error) => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

/// True once the child has exited. It is not reaped (`WNOWAIT`), so its pid, and with it the id
/// of the group it leads, cannot go to another process before `wait`.
pub(crate) fn exited(pid: libc::pid_t) -> std::io::Result<bool> {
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

    pub(crate) fn assert_process_stopped(pid: &str) {
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            let output = Command::new("ps").args(["-p", pid, "-o", "stat="]).output().unwrap();
            let state = String::from_utf8_lossy(&output.stdout);
            if state.trim().is_empty() || state.trim_start().starts_with('Z') { return; }
            assert!(Instant::now() < end, "query helper {pid} is still running");
            std::thread::sleep(Duration::from_millis(10));
        }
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
