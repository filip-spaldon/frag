//! LLM summaries of old turns for transfers (SPEC §10.3 step 4.2). Runs a configurable command
//! with the prompt on stdin, in a frag-owned directory so no agent transcript lands in a project.

use crate::config::{Config, Paths};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(180);
/// Upper bound of the dialog sent to the summarizer (keeps head and tail beyond this).
const MAX_DIALOG_CHARS: usize = 350_000;

/// The user stopped a running transfer.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// What a running summary reports.
#[derive(Clone, Debug, PartialEq)]
pub enum Live {
    /// A command starts; its label, e.g. `claude haiku`.
    Start(String),
    /// Summary characters received so far (`None` for a command that does not stream) and the
    /// time.
    Progress { chars: Option<usize>, elapsed: Duration },
    /// A command failed; the next one is tried.
    Failed { label: String, error: String },
}

#[derive(Clone, Debug)]
pub struct Summary {
    pub text: String,
    /// Model label for the cache (`--model` argument or the binary name).
    pub model: String,
}

pub fn prompt(dialog: &str) -> String {
    let dialog = clip(dialog);
    format!(
        "Produce a dense handoff summary of the conversation below, so that another coding agent can \
continue the work without reading it. Cover: the goal, decisions made, current state, files changed, \
commands run and errors met, open questions, next steps. Maximum 1200 words. Keep identifiers, file \
paths, commands and numbers exact. Reply with the summary only, no preamble.\n\n<conversation>\n{dialog}\n</conversation>\n"
    )
}

fn clip(d: &str) -> String {
    let n = d.chars().count();
    if n <= MAX_DIALOG_CHARS {
        return d.to_string();
    }
    let half = MAX_DIALOG_CHARS / 2;
    let head: String = d.chars().take(half).collect();
    let tail: String = d.chars().skip(n - half).collect();
    format!("{head}\n[... {} characters omitted ...]\n{tail}", n - 2 * half)
}

/// `claude haiku` for `claude -p --model haiku`, `codex exec` for `codex exec`.
fn label_of(cmd: &[String]) -> String {
    let bin = cmd.first().map(|b| Path::new(b).file_name().and_then(|s| s.to_str()).unwrap_or(b).to_string()).unwrap_or_default();
    let model = cmd.iter().position(|a| a == "--model" || a == "-m").and_then(|i| cmd.get(i + 1));
    match model.or_else(|| cmd.iter().skip(1).find(|a| !a.starts_with('-'))) {
        Some(x) => format!("{bin} {x}"),
        None => bin,
    }
}

fn model_of(cmd: &[String]) -> String {
    cmd.iter()
        .position(|a| a == "--model" || a == "-m")
        .and_then(|i| cmd.get(i + 1).cloned())
        .unwrap_or_else(|| cmd.first().cloned().unwrap_or_default())
}

/// Codex features a summary run does without: shell, connectors, plugins, hooks, memories,
/// browser, computer and image tools.
const CODEX_OFF: [&str; 10] =
    ["shell_tool", "unified_exec", "apps", "plugins", "hooks", "memories", "browser_use", "computer_use", "image_generation", "view_image"];

/// Flags that keep a summarizer from acting on what it reads. The dialog is untrusted text, so
/// Claude runs without tools, MCP servers, skills, hooks and plugins, and Codex runs in a
/// read-only sandbox without the user's config, its shell and connectors, and web search. A
/// flag the configured command already sets is left to it.
fn lockdown(base: &str, rest: &[String]) -> Vec<String> {
    let has = |f: &str| rest.iter().any(|a| a == f || a.strip_prefix(f).is_some_and(|r| r.starts_with('=')));
    let mut out: Vec<String> = Vec::new();
    let mut add = |flags: &[&str]| out.extend(flags.iter().map(|s| s.to_string()));
    match base {
        "claude" => {
            if !has("--no-session-persistence") {
                add(&["--no-session-persistence"]);
            }
            if !has("--settings") {
                // Keeps Claude from creating an auto-memory dir for the summaries cwd.
                add(&["--settings", r#"{"autoMemoryEnabled":false}"#]);
            }
            for f in ["--safe-mode", "--strict-mcp-config", "--disable-slash-commands"] {
                if !has(f) {
                    add(&[f]);
                }
            }
            if !has("--tools") {
                add(&["--tools", ""]);
            }
        }
        "codex" if rest.first().is_some_and(|a| a == "exec") => {
            for f in ["--ephemeral", "--skip-git-repo-check", "--ignore-user-config", "--ignore-rules"] {
                if !has(f) {
                    add(&[f]);
                }
            }
            if !has("-s") && !has("--sandbox") {
                add(&["-s", "read-only"]);
            }
            for feat in CODEX_OFF {
                if !rest.windows(2).any(|w| (w[0] == "--disable" || w[0] == "--enable") && w[1] == feat) {
                    add(&["--disable", feat]);
                }
            }
            if !rest.iter().any(|a| a.starts_with("web_search")) {
                add(&["-c", r#"web_search="disabled""#]);
            }
        }
        _ => {}
    }
    out
}

/// One stdout record at most; the rest of a longer line is dropped.
const MAX_LINE: usize = 1 << 20;
/// Summary text kept at most.
const MAX_TEXT: usize = 1 << 20;
/// Stderr kept for the error message.
const MAX_STDERR: usize = 64 << 10;
/// Lines queued between the reader and the loop; a full queue makes the command wait.
const QUEUE: usize = 256;
/// Lines taken in before cancel and the deadline are checked again.
const BATCH: usize = 64;
/// How long output is still read once the command has exited.
const DRAIN: Duration = Duration::from_secs(2);

/// Sends the lines of `out` to `tx`, each cut to `MAX_LINE` bytes.
fn read_lines(out: impl Read, tx: mpsc::SyncSender<String>) {
    let mut r = BufReader::new(out);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match (&mut r).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if buf.last() != Some(&b'\n') && buf.len() > MAX_LINE {
            buf.truncate(MAX_LINE);
            let mut skip = Vec::new();
            loop {
                skip.clear();
                match (&mut r).take(MAX_LINE as u64).read_until(b'\n', &mut skip) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if skip.last() == Some(&b'\n') => break,
                    Ok(_) => {}
                }
            }
        }
        while buf.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
            buf.pop();
        }
        if tx.send(String::from_utf8_lossy(&buf).into_owned()).is_err() {
            break;
        }
    }
}

/// True once the child has exited. It is not reaped (`WNOWAIT`), so its pid, and with it the id
/// of the group it leads, cannot go to another process before `wait`.
fn exited(pid: libc::pid_t) -> std::io::Result<bool> {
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

/// Runs one summary command; the prompt goes to stdin. Claude streams its reply
/// (`stream-json`), so `on` gets the summary characters written so far; for other commands it
/// gets `None` and the time. Fails on timeout, non-zero exit or empty output, and with `Cancelled` as
/// soon as `cancel` is set. The command runs in its own process group: cancel, timeout and its
/// exit stop everything it started, so no helper keeps running or holds the pipes open.
fn run_command(
    cmd: &[String],
    prompt: &str,
    dir: &Path,
    envs: &[(&str, std::path::PathBuf)],
    timeout: Duration,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Option<usize>, Duration),
) -> Result<String> {
    use std::os::unix::process::CommandExt;
    let (bin, rest) = cmd.split_first().context("empty summary command")?;
    let mut c = Command::new(bin);
    c.args(rest);
    for (k, v) in envs {
        c.env(k, v);
    }
    let base = Path::new(bin).file_name().and_then(|s| s.to_str()).unwrap_or("");
    c.args(lockdown(base, rest));
    let mut stream =
        rest.iter().any(|a| a == "--output-format=stream-json") || rest.windows(2).any(|w| w[0] == "--output-format" && w[1] == "stream-json");
    if base == "claude" && !rest.iter().any(|a| a.starts_with("--output-format")) {
        c.args(["--output-format", "stream-json", "--verbose", "--include-partial-messages"]);
        stream = true;
    }
    c.current_dir(dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    let mut child = c.spawn().with_context(|| format!("starting {bin}"))?;
    let group = child.id() as libc::pid_t;
    // SAFETY: kill(2) only sends a signal; a negative pid names the group the child leads.
    let kill_group = || unsafe {
        libc::kill(-group, libc::SIGKILL);
    };
    let mut stdin = child.stdin.take().unwrap();
    let p = prompt.to_string();
    // The writer and the readers are not joined: a process that left the group could keep a
    // pipe open; they end when the pipes close.
    std::thread::spawn(move || {
        let _ = stdin.write_all(p.as_bytes());
    });
    let out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::sync_channel::<String>(QUEUE);
    std::thread::spawn(move || read_lines(out, tx));
    let (etx, erx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let (mut keep, mut chunk) = (Vec::new(), [0u8; 8192]);
        loop {
            match err.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => keep.extend_from_slice(&chunk[..n.min(MAX_STDERR.saturating_sub(keep.len()))]),
            }
        }
        let _ = etx.send(String::from_utf8_lossy(&keep).into_owned());
    });
    let mut text = String::new();
    // The final `result` record of a stream: its text and whether it is an error.
    let mut result: Option<(String, bool)> = None;
    // A line was cut at MAX_LINE (a stream record then no longer parses).
    let mut cut = false;
    let mut take = |line: String, text: &mut String| {
        cut |= line.len() + 3 >= MAX_LINE;
        if !stream {
            if text.len() < MAX_TEXT {
                text.push_str(&line);
                text.push('\n');
            }
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { return };
        match v.get("type").and_then(Value::as_str) {
            Some("stream_event") => {
                let d = v.pointer("/event/delta");
                if d.and_then(|d| d.get("type")).and_then(Value::as_str) == Some("text_delta")
                    && let Some(t) = d.and_then(|d| d.get("text")).and_then(Value::as_str)
                    && text.len() < MAX_TEXT
                {
                    text.push_str(t);
                }
            }
            Some("result") => {
                let r = v.get("result").and_then(Value::as_str).unwrap_or("").to_string();
                result = Some((r, v.get("is_error").and_then(Value::as_bool).unwrap_or(false)));
            }
            _ => {}
        }
    };
    let t0 = Instant::now();
    loop {
        for _ in 0..BATCH {
            let Ok(l) = rx.try_recv() else { break };
            take(l, &mut text);
        }
        on(stream.then(|| text.chars().count()), t0.elapsed());
        match exited(group) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => {
                kill_group();
                let _ = child.wait();
                return Err(e).context("waiting for the summary command");
            }
        }
        if cancel.load(Ordering::Relaxed) {
            kill_group();
            let _ = child.wait();
            return Err(anyhow::Error::new(Cancelled));
        }
        if t0.elapsed() > timeout {
            kill_group();
            let _ = child.wait();
            bail!("{bin} timed out after {}s", timeout.as_secs());
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(l) => take(l, &mut text),
            // Stdout is closed but the command still runs: wait without spinning.
            Err(mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    // Whatever the command left behind would keep running and hold the pipes open. The leader
    // is not reaped yet, so the group id is still ours.
    kill_group();
    let status = child.wait().context("waiting for the summary command")?;
    let end = Instant::now() + DRAIN;
    while let Ok(l) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
        take(l, &mut text);
    }
    on(stream.then(|| text.chars().count()), t0.elapsed());
    let stderr = erx.recv_timeout(end.saturating_duration_since(Instant::now())).unwrap_or_default();
    let (result_text, result_error) = result.unwrap_or_default();
    if !status.success() || result_error {
        let why = if result_error || stderr.trim().is_empty() { result_text.trim() } else { stderr.trim() };
        bail!("{bin} failed ({status}): {}", why.chars().take(300).collect::<String>());
    }
    let text = if stream && !result_text.trim().is_empty() { result_text } else { text };
    let text = text.trim().to_string();
    if text.is_empty() && cut {
        bail!("{bin} wrote a line over {} MB; it was cut and the reply lost", MAX_LINE >> 20);
    }
    if text.is_empty() {
        bail!("{bin} produced no output");
    }
    Ok(text)
}

/// Returned by `run_prompt` when every configured command fails (or none is set), so `summarize`
/// can map command exhaustion to `Ok(None)` while still propagating setup and cancel errors.
#[derive(Debug)]
struct AllCommandsFailed(Option<anyhow::Error>);

impl std::fmt::Display for AllCommandsFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(_) => f.write_str("all summary commands failed"),
            None => f.write_str("no summary command configured"),
        }
    }
}

impl std::error::Error for AllCommandsFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.as_ref().map(|e| e.as_ref())
    }
}

/// Runs an arbitrary locked-down prompt through the configured summary command (with fallback),
/// using frag's own agent homes and tool lockdown (no tools, no MCP, no session persistence).
pub fn run_prompt(
    paths: &Paths,
    cfg: &Config,
    prompt_text: &str,
    cancel: &AtomicBool,
    on_live: &mut dyn FnMut(Live),
) -> Result<Summary> {
    let dir = paths.data_dir.join("summaries");
    std::fs::create_dir_all(&dir)?;
    let mut last_err = None;
    for cmd in [&cfg.transfer.summary_command, &cfg.transfer.fallback_summary_command] {
        if cmd.is_empty() {
            continue;
        }
        let label = label_of(cmd);
        on_live(Live::Start(label.clone()));
        // The runner uses frag's own agent home, like every frag launch.
        let base = cmd.first().map(|b| Path::new(b).file_name().and_then(|s| s.to_str()).unwrap_or("").to_string()).unwrap_or_default();
        let envs: Vec<(&str, std::path::PathBuf)> = match base.as_str() {
            "claude" => vec![("CLAUDE_CONFIG_DIR", paths.claude_root())],
            "codex" => vec![("CODEX_HOME", paths.codex_root())],
            _ => Vec::new(),
        };
        match run_command(cmd, prompt_text, &dir, &envs, TIMEOUT, cancel, &mut |chars, elapsed| {
            on_live(Live::Progress { chars, elapsed })
        }) {
            Ok(text) => return Ok(Summary { text, model: model_of(cmd) }),
            Err(e) if e.is::<Cancelled>() => return Err(e),
            Err(e) => {
                let error = format!("{e:#}").lines().next().unwrap_or("").to_string();
                on_live(Live::Failed { label, error });
                last_err = Some(e);
            }
        }
    }
    Err(anyhow::Error::new(AllCommandsFailed(last_err)))
}

/// Summarizes a dialog with the configured command, then the fallback, reporting progress to
/// `on`. `None` when both fail; `Cancelled` when `cancel` is set.
pub fn summarize(dialog: &str, paths: &Paths, cfg: &Config, cancel: &AtomicBool, on: &mut dyn FnMut(Live)) -> Result<Option<Summary>> {
    let p = prompt(dialog);
    match run_prompt(paths, cfg, &p, cancel, on) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.is::<AllCommandsFailed>() => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(cmd: &[&str], timeout: Duration, cancel: &AtomicBool, seen: &mut Vec<Option<usize>>) -> Result<String> {
        let d = tempfile::tempdir().unwrap();
        let cmd: Vec<String> = cmd.iter().map(|s| s.to_string()).collect();
        run_command(&cmd, "hello", d.path(), &[], timeout, cancel, &mut |chars, _| seen.push(chars))
    }

    #[test]
    fn runs_command_with_stdin_and_fails_cleanly() {
        let no = AtomicBool::new(false);
        let mut seen = Vec::new();
        assert_eq!(run(&["sh", "-c", "cat"], Duration::from_secs(5), &no, &mut seen).unwrap(), "hello");
        // A plain command reports no characters, only time.
        assert!(seen.iter().all(Option::is_none));
        assert!(run(&["sh", "-c", "exit 3"], Duration::from_secs(5), &no, &mut seen).is_err());
        assert!(run(&["sh", "-c", "sleep 5"], Duration::from_millis(300), &no, &mut seen).is_err());
    }

    #[test]
    fn streams_text_and_takes_the_result() {
        // What `claude -p --output-format stream-json --include-partial-messages` prints.
        let script = r#"cat >/dev/null
printf '%s\n' '{"type":"system","subtype":"init"}'
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"The goal "}}}'
sleep 0.3
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"is X."}}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"The goal is X."}'"#;
        let no = AtomicBool::new(false);
        let mut seen = Vec::new();
        let out = run(&["sh", "-c", script, "sh", "--output-format", "stream-json"], Duration::from_secs(5), &no, &mut seen).unwrap();
        assert_eq!(out, "The goal is X.");
        let out = run(&["sh", "-c", script, "sh", "--output-format=stream-json"], Duration::from_secs(5), &no, &mut Vec::new()).unwrap();
        assert_eq!(out, "The goal is X.");
        assert!(seen.contains(&Some(9)) && seen.last() == Some(&Some(14)), "{seen:?}");
        // An error result fails even with exit 0.
        let err = r#"cat >/dev/null; printf '%s\n' '{"type":"result","is_error":true,"result":"usage limit reached"}'"#;
        let e = run(&["sh", "-c", err, "sh", "--output-format", "stream-json"], Duration::from_secs(5), &no, &mut seen).unwrap_err();
        assert!(format!("{e:#}").contains("usage limit reached"), "{e:#}");
    }

    #[test]
    fn closed_stdout_does_not_spin() {
        // The command closes stdout, then keeps running for a while.
        let no = AtomicBool::new(false);
        let mut seen = Vec::new();
        let out = run(&["sh", "-c", "cat >/dev/null; echo done; exec >&-; sleep 1"], Duration::from_secs(5), &no, &mut seen).unwrap();
        assert_eq!(out, "done");
        assert!(seen.len() < 40, "{} progress calls in about a second", seen.len());
    }

    #[test]
    fn cancel_kills_the_command() {
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            c2.store(true, Ordering::Relaxed);
        });
        let t = Instant::now();
        let e = run(&["sh", "-c", "sleep 10"], Duration::from_secs(30), &cancel, &mut Vec::new()).unwrap_err();
        assert!(e.is::<Cancelled>() && t.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn summarizers_run_without_tools() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let c = lockdown("claude", &s(&["-p", "--model", "haiku"]));
        for f in ["--safe-mode", "--strict-mcp-config", "--disable-slash-commands", "--no-session-persistence"] {
            assert!(c.contains(&f.to_string()), "{f}: {c:?}");
        }
        let t = c.iter().position(|a| a == "--tools").unwrap();
        assert_eq!(c[t + 1], "");
        // A flag the user set stays theirs.
        assert!(!lockdown("claude", &s(&["-p", "--tools", "Read"])).contains(&"--tools".to_string()));
        let j = lockdown("codex", &s(&["exec"])).join(" ");
        for f in ["-s read-only", "--ignore-user-config", "--disable shell_tool", "--disable unified_exec", "--disable apps", "web_search"] {
            assert!(j.contains(f), "{f}: {j}");
        }
        assert!(!lockdown("codex", &s(&["exec", "--sandbox=workspace-write"])).contains(&"-s".to_string()));
        assert!(lockdown("codex", &s(&["review"])).is_empty() && lockdown("sh", &s(&["-c", "cat"])).is_empty());
    }

    #[test]
    fn exit_and_cancel_stop_what_the_command_started() {
        // The command exits at once but leaves a child holding stdout: no 30 s wait.
        let no = AtomicBool::new(false);
        let t = Instant::now();
        let out = run(&["sh", "-c", "cat >/dev/null; sleep 30 & echo ok"], Duration::from_secs(60), &no, &mut Vec::new()).unwrap();
        assert_eq!(out, "ok");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        // Cancel stops a child of the command too.
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            c2.store(true, Ordering::Relaxed);
        });
        let e = run(&["sh", "-c", &script], Duration::from_secs(60), &cancel, &mut Vec::new()).unwrap_err();
        assert!(e.is::<Cancelled>());
        let pid = std::fs::read_to_string(&pidfile).unwrap().trim().to_string();
        let gone = (0..40).any(|_| {
            let dead = process_dead_or_zombie(&pid);
            if !dead {
                std::thread::sleep(Duration::from_millis(50));
            }
            dead
        });
        assert!(gone, "sleep {pid} still runs");
    }

    #[cfg(target_os = "linux")]
    fn process_dead_or_zombie(pid: &str) -> bool {
        let st = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        // Gone, or a zombie waiting for its new parent.
        st.is_empty() || st.rsplit(')').next().is_some_and(|r| r.trim_start().starts_with('Z'))
    }

    #[cfg(not(target_os = "linux"))]
    fn process_dead_or_zombie(pid: &str) -> bool {
        let Ok(out) = Command::new("ps").args(["-o", "state=", "-p", pid]).output() else {
            return true;
        };
        if !out.status.success() {
            return true;
        }
        let st = String::from_utf8_lossy(&out.stdout);
        let st = st.trim();
        st.is_empty() || st.starts_with('Z')
    }

    #[test]
    fn overlong_lines_are_cut() {
        let no = AtomicBool::new(false);
        let script = format!("cat >/dev/null; head -c {} /dev/zero | tr '\\0' x; echo; echo tail", MAX_LINE * 3);
        let out = run(&["sh", "-c", &script], Duration::from_secs(10), &no, &mut Vec::new()).unwrap();
        // The 3 MB line is cut to MAX_LINE; text beyond MAX_TEXT is not kept.
        assert!(out.len() == MAX_LINE && out.bytes().all(|b| b == b'x'), "{}", out.len());
    }

    #[test]
    fn clip_keeps_head_and_tail() {
        let long = "a".repeat(MAX_DIALOG_CHARS) + &"b".repeat(MAX_DIALOG_CHARS);
        let c = clip(&long);
        assert!(c.starts_with('a') && c.ends_with('b') && c.contains("omitted"));
        assert_eq!(model_of(&["claude".into(), "-p".into(), "--model".into(), "haiku".into()]), "haiku");
        assert_eq!(label_of(&["claude".into(), "-p".into(), "--model".into(), "haiku".into()]), "claude haiku");
        assert_eq!(label_of(&["/usr/bin/codex".into(), "exec".into()]), "codex exec");
    }

    #[test]
    fn run_prompt_uses_fallback_and_reports_live() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        let mut cfg = Config::default();
        let sv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        cfg.transfer.summary_command = sv(&["sh", "-c", "exit 2"]);
        cfg.transfer.fallback_summary_command = sv(&["sh", "-c", "cat", "sh", "--model", "fb"]);
        let no = AtomicBool::new(false);
        let mut events = Vec::new();
        let out = run_prompt(&paths, &cfg, "custom prompt", &no, &mut |ev| events.push(ev)).unwrap();
        assert_eq!(out.text, "custom prompt");
        assert_eq!(out.model, "fb");
        assert!(paths.data_dir.join("summaries").is_dir());
        assert!(matches!(events.first(), Some(Live::Start(_))));
        assert!(events.iter().any(|e| matches!(e, Live::Failed { .. })));
    }

    #[test]
    fn summarize_delegates_and_handles_exhaustion_and_cancel() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        let mut cfg = Config::default();
        let sv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        cfg.transfer.summary_command = sv(&["sh", "-c", "exit 1"]);
        cfg.transfer.fallback_summary_command = sv(&["sh", "-c", "exit 1"]);
        let no = AtomicBool::new(false);
        assert!(run_prompt(&paths, &cfg, "p", &no, &mut |_| {}).is_err());
        assert!(summarize("hello", &paths, &cfg, &no, &mut |_| {}).unwrap().is_none());

        cfg.transfer.summary_command = sv(&["sh", "-c", "cat"]);
        cfg.transfer.fallback_summary_command.clear();
        let some = summarize("dialog text", &paths, &cfg, &no, &mut |_| {}).unwrap().unwrap();
        assert!(some.text.contains("<conversation>\ndialog text\n</conversation>"));

        let yes = AtomicBool::new(true);
        cfg.transfer.summary_command = sv(&["sh", "-c", "sleep 5"]);
        let err = summarize("dialog", &paths, &cfg, &yes, &mut |_| {}).unwrap_err();
        assert!(err.is::<Cancelled>());
    }
}
