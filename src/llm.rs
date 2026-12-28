//! Runs prompts in a frag-owned directory with bounded output and cancellation.

use crate::config::{Config, Paths};
use crate::model::AgentKind;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(180);

/// The user stopped the running command.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// Events from a running prompt.
#[derive(Clone, Debug, PartialEq)]
pub enum Live {
    /// A command starts; its label, e.g. `claude haiku`.
    Start(String),
    /// Output characters received so far (`None` for a command that does not stream) and the
    /// time.
    Progress { chars: Option<usize>, elapsed: Duration },
    /// A command failed; the next one is tried.
    Failed { label: String, error: String },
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

/// Codex features the runner disables: shell, connectors, plugins, hooks, memories,
/// browser, computer and image tools.
const CODEX_OFF: [&str; 10] =
    ["shell_tool", "unified_exec", "apps", "plugins", "hooks", "memories", "browser_use", "computer_use", "image_generation", "view_image"];

/// The actions of Agy, each denied to the runner.
const AGY_OFF: [&str; 8] = ["command", "read_file", "write_file", "edit_file", "read_url", "execute_url", "mcp", "unsandboxed"];

/// Flags that keep the runner from acting on untrusted prompt input.
/// Claude runs without tools, MCP servers, skills, hooks and plugins, and Codex runs in a
/// read-only sandbox without the user's config, its shell and connectors, and web search. Agy only plans, in
/// its sandbox, and every action is denied. Copilot has no tools and no instructions of the user. The agent is known by its program (`Config::agent_of`), whatever that is called. A flag the configured command already sets is left to it.
fn lockdown(agent: Option<AgentKind>, rest: &[String]) -> Vec<String> {
    let has = |f: &str| rest.iter().any(|a| a == f || a.strip_prefix(f).is_some_and(|r| r.starts_with('=')));
    let mut out: Vec<String> = Vec::new();
    let mut add = |flags: &[&str]| out.extend(flags.iter().map(|s| s.to_string()));
    match agent {
        Some(AgentKind::Claude) => {
            if !has("--no-session-persistence") {
                add(&["--no-session-persistence"]);
            }
            if !has("--settings") {
                // Keeps Claude from creating an auto-memory directory for the runner.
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
        Some(AgentKind::Codex) if rest.first().is_some_and(|a| a == "exec") => {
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
        Some(AgentKind::Agy) => {
            if !has("--settings") {
                let deny: Vec<String> = AGY_OFF.iter().map(|action| format!("{action}(*)")).collect();
                add(&["--settings", &serde_json::json!({"permissions": {"allow": [], "deny": deny}}).to_string()]);
            }
            if !has("--mode") {
                add(&["--mode", "plan"]);
            }
            for f in ["--sandbox", "--disable-slash-commands", "--no-server"] {
                if !has(f) {
                    add(&[f]);
                }
            }
            // The prompt comes over stdin: everybody can read a command line.
            add(&["--input-format", "stream-json", "--output-format", "stream-json", "-p="]);
        }
        Some(AgentKind::Copilot) => {
            if !has("--available-tools") {
                add(&["--available-tools="]);
            }
            for f in ["--disable-builtin-mcps", "--no-custom-instructions", "--no-ask-user", "--no-auto-update", "--no-color"] {
                if !has(f) {
                    add(&[f]);
                }
            }
            if !has("--sync-session") {
                add(&["--sync-session=off"]);
            }
        }
        _ => {}
    }
    out
}

/// A home folder of its own for one run, gone with it.
struct Home(std::path::PathBuf);

/// A folder this old belongs to a run that was killed: none takes that long.
const LEFT_BEHIND: Duration = Duration::from_secs(60 * 60);

impl Home {
    fn new(dir: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        for entry in std::fs::read_dir(dir)?.flatten().filter(|entry| entry.file_name().to_string_lossy().starts_with("home-")) {
            let age = entry.metadata().and_then(|of| of.modified()).ok().and_then(|at| at.elapsed().ok());
            if age.is_some_and(|age| age > LEFT_BEHIND) { let _ = std::fs::remove_dir_all(entry.path()); }
        }
        let home = dir.join(format!("home-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new().mode(0o700).create(&home)?;
        Ok(Self(home))
    }
}

impl Drop for Home {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

/// One stdout record at most; the rest of a longer line is dropped.
const MAX_LINE: usize = 1 << 20;
/// Output text kept at most.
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

/// Runs one LLM command; the prompt goes to stdin. Claude streams its reply
/// (`stream-json`), so `on` gets the reply characters written so far; for other commands it
/// gets `None` and the time. Fails on timeout, non-zero exit or empty output, and with `Cancelled` as
/// soon as `cancel` is set. The command runs in its own process group: cancel, timeout and its
/// exit stop everything it started, so no helper keeps running or holds the pipes open.
fn run_command(
    agent: Option<AgentKind>,
    cmd: &[String],
    prompt: &str,
    dir: &Path,
    timeout: Duration,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Option<usize>, Duration),
) -> Result<String> {
    use std::os::unix::process::CommandExt;
    let (bin, rest) = cmd.split_first().context("empty LLM command")?;
    let mut c = Command::new(bin);
    c.args(rest);
    c.args(lockdown(agent, rest));
    let agy = agent == Some(AgentKind::Agy);
    // Agy keeps every conversation in its home. Where it finds its sign-in without that, it gets another one.
    let home = if agy && crate::launch::agy_sign_in(&mut c) { Some(Home::new(dir)?) } else { None };
    if let Some(home) = &home { c.env("HOME", &home.0); }
    // Copilot too, and it finds its sign-in in the keyring. A home of its own also has no MCP servers, hooks and skills of the user.
    let own = if agent == Some(AgentKind::Copilot) { Some(Home::new(dir)?) } else { None };
    if let Some(home) = &own { c.env("COPILOT_HOME", &home.0).env_remove("COPILOT_ALLOW_ALL"); }
    let mut stream =
        rest.iter().any(|a| a == "--output-format=stream-json") || rest.windows(2).any(|w| w[0] == "--output-format" && w[1] == "stream-json");
    if agent == Some(AgentKind::Claude) && !rest.iter().any(|a| a.starts_with("--output-format")) {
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
    stream |= agy;
    let p = if agy { format!("{}\n", serde_json::json!({"event": "user", "message": {"content": prompt}})) } else { prompt.to_string() };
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
        if agy {
            let word = |at: &str| v.pointer(at).and_then(Value::as_str).unwrap_or_default();
            match word("/event") {
                "step_update" if word("/step_update/step_type") == "agent_response" && text.len() < MAX_TEXT => text.push_str(word("/step_update/text_delta")),
                "result" => {
                    let failed = word("/result/status") != "SUCCESS";
                    result = Some((word(if failed { "/result/error" } else { "/result/response" }).to_string(), failed));
                }
                _ => {}
            }
            return;
        }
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
        match crate::query_child::exited(group) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => {
                kill_group();
                let _ = child.wait();
                return Err(e).context("waiting for the LLM command");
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
    let status = child.wait().context("waiting for the LLM command")?;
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

/// Returned when every configured command fails or none is set.
#[derive(Debug)]
struct AllCommandsFailed(Option<anyhow::Error>);

impl std::fmt::Display for AllCommandsFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(_) => f.write_str("all LLM commands failed"),
            None => f.write_str("no LLM command configured"),
        }
    }
}

impl std::error::Error for AllCommandsFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.as_ref().map(|e| e.as_ref())
    }
}

/// Asks a small question of frag's own: the small models in turn (`Config::small_models`), locked down as in `run_prompt`, until one
/// answers. All of them together have this long: one that hangs takes at most half of what is left, unless it is the last one.
pub fn run_small(paths: &Paths, cfg: &Config, prompt: &str, timeout: Duration, cancel: &AtomicBool) -> Result<String> {
    let dir = paths.data_dir.join("summaries");
    std::fs::create_dir_all(&dir)?;
    let end = Instant::now() + timeout;
    let mut failed = None;
    let mut commands = cfg.small_models().into_iter().peekable();
    while let Some(command) = commands.next() {
        let left = end.saturating_duration_since(Instant::now()) / if commands.peek().is_some() { 2 } else { 1 };
        if left.is_zero() { break; }
        // A test names its own program by its path.
        #[cfg(test)]
        assert!(!matches!(command[0].as_str(), "claude" | "codex" | "agy" | "copilot"), "a test would start an agent");
        match run_command(cfg.agent_of(&command[0]), &command, prompt, &dir, left, cancel, &mut |_, _| {}) {
            Err(error) if !error.is::<Cancelled>() => failed = failed.or(Some(error)),
            said => return said,
        }
    }
    Err(failed.unwrap_or_else(|| anyhow::anyhow!(Config::NO_AGENT)))
}

/// Runs an arbitrary locked-down prompt through the configured LLM command (with fallback),
/// using the agent's native environment and tool lockdown (no tools, no MCP, no session persistence).
pub fn run_prompt(
    paths: &Paths,
    cfg: &Config,
    prompt_text: &str,
    cancel: &AtomicBool,
    on_live: &mut dyn FnMut(Live),
) -> Result<String> {
    let dir = paths.data_dir.join("summaries");
    std::fs::create_dir_all(&dir)?;
    let mut last_err = None;
    for cmd in [&cfg.memory.llm_command, &cfg.memory.llm_fallback_command] {
        if cmd.is_empty() {
            continue;
        }
        let label = label_of(cmd);
        // The defaults of the config are real agents. A test names its own program by its path.
        #[cfg(test)]
        assert!(!matches!(cmd[0].as_str(), "claude" | "codex" | "agy" | "copilot"), "a test would start {label}");
        on_live(Live::Start(label.clone()));
        match run_command(cfg.agent_of(&cmd[0]), cmd, prompt_text, &dir, TIMEOUT, cancel, &mut |chars, elapsed| {
            on_live(Live::Progress { chars, elapsed })
        }) {
            Ok(text) => return Ok(text),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn run(cmd: &[&str], timeout: Duration, cancel: &AtomicBool, seen: &mut Vec<Option<usize>>) -> Result<String> {
        let d = tempfile::tempdir().unwrap();
        let cmd: Vec<String> = cmd.iter().map(|s| s.to_string()).collect();
        run_command(None, &cmd, "hello", d.path(), timeout, cancel, &mut |chars, _| seen.push(chars))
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
    fn agy_answers_from_another_home_and_may_do_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let agy = d.path().join("agy");
        std::fs::write(&agy, r#"#!/bin/sh
read -r line
printf '%s\n' "$HOME" "$*" "$line" >"$0.told"
printf '%s\n' '{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"It "}}'
[ -e "$0.fail" ] && printf '%s\n' '{"event":"result","result":{"status":"ERROR","response":"","error":"quota reached"}}' && exit 0
printf '%s\n' '{"event":"result","result":{"status":"SUCCESS","response":"It deletes build.\n"}}'
"#).unwrap();
        std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ask = || run_command(Some(AgentKind::Agy), &[agy.display().to_string(), "--effort".into(), "low".into()], "what does\n\"rm\" do", d.path(), Duration::from_secs(5), &AtomicBool::new(false), &mut |_, _| {});
        assert_eq!(ask().unwrap(), "It deletes build.");
        let told = std::fs::read_to_string(d.path().join("agy.told")).unwrap();
        let (home, rest) = told.split_once('\n').unwrap();
        let own = Path::new(home).starts_with(d.path());
        assert!(own && !Path::new(home).exists() || Some(home) == std::env::var("HOME").ok().as_deref(), "{home}");
        for part in ["--effort low", r#""deny":["command(*)","read_file(*)""#, "--mode plan", "--sandbox", "-p=\n", r#""content":"what does\n\"rm\" do""#] {
            assert!(rest.contains(part), "{part}: {rest}");
        }
        std::fs::write(d.path().join("agy.fail"), "").unwrap();
        assert!(format!("{:#}", ask().unwrap_err()).contains("quota reached"));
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
    fn agent_prompts_run_without_tools() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let c = lockdown(Some(AgentKind::Claude), &s(&["-p", "--model", "haiku"]));
        for f in ["--safe-mode", "--strict-mcp-config", "--disable-slash-commands", "--no-session-persistence"] {
            assert!(c.contains(&f.to_string()), "{f}: {c:?}");
        }
        let t = c.iter().position(|a| a == "--tools").unwrap();
        assert_eq!(c[t + 1], "");
        // A flag the user set stays theirs.
        assert!(!lockdown(Some(AgentKind::Claude), &s(&["-p", "--tools", "Read"])).contains(&"--tools".to_string()));
        let j = lockdown(Some(AgentKind::Codex), &s(&["exec"])).join(" ");
        for f in ["-s read-only", "--ignore-user-config", "--disable shell_tool", "--disable unified_exec", "--disable apps", "web_search"] {
            assert!(j.contains(f), "{f}: {j}");
        }
        assert!(!lockdown(Some(AgentKind::Codex), &s(&["exec", "--sandbox=workspace-write"])).contains(&"-s".to_string()));
        assert!(lockdown(Some(AgentKind::Codex), &s(&["review"])).is_empty() && lockdown(None, &s(&["-c", "cat"])).is_empty());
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
    fn run_prompt_uses_fallback_and_reports_live() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        let mut cfg = Config::default();
        let sv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        cfg.memory.llm_command = sv(&["sh", "-c", "exit 2"]);
        cfg.memory.llm_fallback_command = sv(&["sh", "-c", "cat", "sh", "--model", "fb"]);
        let no = AtomicBool::new(false);
        let mut events = Vec::new();
        let out = run_prompt(&paths, &cfg, "custom prompt", &no, &mut |ev| events.push(ev)).unwrap();
        assert_eq!(out, "custom prompt");
        assert!(paths.data_dir.join("summaries").is_dir());
        assert!(matches!(events.first(), Some(Live::Start(_))));
        assert!(events.iter().any(|e| matches!(e, Live::Failed { .. })));
    }

    #[test]
    fn run_prompt_returns_error_when_all_commands_fail() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        let mut cfg = Config::default();
        cfg.memory.llm_command = vec!["sh".into(), "-c".into(), "exit 2".into()];
        cfg.memory.llm_fallback_command = vec!["sh".into(), "-c".into(), "exit 3".into()];
        let mut failures = 0;
        let err = run_prompt(&paths, &cfg, "prompt", &AtomicBool::new(false), &mut |event| {
            if matches!(event, Live::Failed { .. }) {
                failures += 1;
            }
        }).unwrap_err();
        assert!(err.is::<AllCommandsFailed>(), "{err:#}");
        assert_eq!(failures, 2);
    }

    #[test]
    fn run_prompt_returns_cancelled_without_trying_fallback() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        let mut cfg = Config::default();
        cfg.memory.llm_command = vec!["sh".into(), "-c".into(), "exec sleep 30".into()];
        cfg.memory.llm_fallback_command = vec!["sh".into(), "-c".into(), "cat".into()];
        let mut starts = 0;
        let err = run_prompt(&paths, &cfg, "prompt", &AtomicBool::new(true), &mut |event| {
            if matches!(event, Live::Start(_)) {
                starts += 1;
            }
        }).unwrap_err();
        assert!(err.is::<Cancelled>(), "{err:#}");
        assert_eq!(starts, 1);
    }

    #[test]
    fn small_questions_go_on_to_the_next_agent_and_stay_locked_down() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        let program = |name: &str, script: &str| {
            let path = home.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' \"$@\" >\"$0.told\"\n{script}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.display().to_string()
        };
        // Both have other names than the programs of their agents.
        let mut cfg = Config::default();
        cfg.frag.agents = vec!["claude".into(), "codex".into()];
        cfg.agents.claude.binary = program("my-first", "echo 'no quota' >&2; exit 1");
        cfg.agents.codex.binary = program("my-second", "echo 'It builds.'");
        (cfg.memory.llm_command, cfg.memory.llm_fallback_command) = Default::default();
        let ask = |cfg: &Config| run_small(&paths, cfg, "what does it do", Duration::from_secs(10), &AtomicBool::new(false));
        assert_eq!(ask(&cfg).unwrap(), "It builds.");
        let told = |name: &str| std::fs::read_to_string(home.path().join(format!("{name}.told"))).unwrap();
        assert!(told("my-first").contains("--strict-mcp-config") && told("my-second").contains("read-only"));
        // One that hangs leaves time for the next.
        let hangs = program("my-first", "exec sleep 60");
        assert_eq!(run_small(&paths, &cfg, "what does it do", Duration::from_secs(4), &AtomicBool::new(false)).unwrap(), "It builds.", "{hangs}");
        program("my-first", "echo 'no quota' >&2; exit 1");
        cfg.frag.agents.pop();
        assert!(ask(&cfg).unwrap_err().to_string().contains("no quota"));
        cfg.frag.agents.clear();
        assert_eq!(ask(&cfg).unwrap_err().to_string(), Config::NO_AGENT);
    }

    #[test]
    fn a_home_that_a_killed_run_left_goes() {
        let dir = tempfile::tempdir().unwrap();
        let [old, new, other] = ["home-old", "home-new", "notes"].map(|name| dir.path().join(name));
        for path in [&old, &new, &other] { std::fs::create_dir(path).unwrap(); }
        let past = std::time::SystemTime::now() - LEFT_BEHIND * 2;
        for path in [&old, &other] { std::fs::File::open(path).unwrap().set_modified(past).unwrap(); }
        let home = Home::new(dir.path()).unwrap();
        assert!(!old.exists() && new.exists() && other.exists() && home.0.exists());
    }

    #[test]
    fn command_labels_include_model_or_subcommand() {
        assert_eq!(label_of(&["claude".into(), "-p".into(), "--model".into(), "haiku".into()]), "claude haiku");
        assert_eq!(label_of(&["/usr/bin/codex".into(), "exec".into()]), "codex exec");
    }
}
