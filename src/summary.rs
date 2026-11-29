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

/// Runs one summary command; the prompt goes to stdin. Claude streams its reply
/// (`stream-json`), so `on` gets the summary characters written so far; for other commands it
/// gets `None` and the time. Fails on timeout, non-zero exit or empty output, and with `Cancelled` as
/// soon as `cancel` is set (the command is killed).
fn run_command(
    cmd: &[String],
    prompt: &str,
    dir: &Path,
    timeout: Duration,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Option<usize>, Duration),
) -> Result<String> {
    let (bin, rest) = cmd.split_first().context("empty summary command")?;
    let mut c = Command::new(bin);
    c.args(rest);
    let base = Path::new(bin).file_name().and_then(|s| s.to_str()).unwrap_or("");
    let mut stream =
        rest.iter().any(|a| a == "--output-format=stream-json") || rest.windows(2).any(|w| w[0] == "--output-format" && w[1] == "stream-json");
    if base == "claude" {
        if !rest.iter().any(|a| a == "--no-session-persistence") {
            c.arg("--no-session-persistence");
            // Keeps Claude from creating an auto-memory dir for the summaries cwd.
            c.args(["--settings", r#"{"autoMemoryEnabled":false}"#]);
        }
        if !rest.iter().any(|a| a.starts_with("--output-format")) {
            c.args(["--output-format", "stream-json", "--verbose", "--include-partial-messages"]);
            stream = true;
        }
    }
    c.current_dir(dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().with_context(|| format!("starting {bin}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let p = prompt.to_string();
    let w = std::thread::spawn(move || {
        let _ = stdin.write_all(p.as_bytes());
    });
    let out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel::<String>();
    let ro = std::thread::spawn(move || {
        for line in BufReader::new(out).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let re = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let mut text = String::new();
    // The final `result` record of a stream: its text and whether it is an error.
    let mut result: Option<(String, bool)> = None;
    let mut take = |line: String, text: &mut String| {
        if !stream {
            text.push_str(&line);
            text.push('\n');
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { return };
        match v.get("type").and_then(Value::as_str) {
            Some("stream_event") => {
                let d = v.pointer("/event/delta");
                if d.and_then(|d| d.get("type")).and_then(Value::as_str) == Some("text_delta")
                    && let Some(t) = d.and_then(|d| d.get("text")).and_then(Value::as_str)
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
    let status = loop {
        while let Ok(l) = rx.try_recv() {
            take(l, &mut text);
        }
        on(stream.then(|| text.chars().count()), t0.elapsed());
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(anyhow::Error::new(Cancelled));
        }
        if t0.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{bin} timed out after {}s", timeout.as_secs());
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(l) => take(l, &mut text),
            // Stdout is closed but the command still runs: wait without spinning.
            Err(mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    let _ = w.join();
    let _ = ro.join();
    while let Ok(l) = rx.try_recv() {
        take(l, &mut text);
    }
    on(stream.then(|| text.chars().count()), t0.elapsed());
    let stderr = re.join().unwrap_or_default();
    let (result_text, result_error) = result.unwrap_or_default();
    if !status.success() || result_error {
        let why = if result_error || stderr.trim().is_empty() { result_text.trim() } else { stderr.trim() };
        bail!("{bin} failed ({status}): {}", why.chars().take(300).collect::<String>());
    }
    let text = if stream && !result_text.trim().is_empty() { result_text } else { text };
    let text = text.trim().to_string();
    if text.is_empty() {
        bail!("{bin} produced no output");
    }
    Ok(text)
}

/// Summarizes a dialog with the configured command, then the fallback, reporting progress to
/// `on`. `None` when both fail; `Cancelled` when `cancel` is set.
pub fn summarize(dialog: &str, paths: &Paths, cfg: &Config, cancel: &AtomicBool, on: &mut dyn FnMut(Live)) -> Result<Option<Summary>> {
    let dir = paths.data_dir.join("summaries");
    std::fs::create_dir_all(&dir)?;
    let p = prompt(dialog);
    for cmd in [&cfg.transfer.summary_command, &cfg.transfer.fallback_summary_command] {
        if cmd.is_empty() {
            continue;
        }
        let label = label_of(cmd);
        on(Live::Start(label.clone()));
        match run_command(cmd, &p, &dir, TIMEOUT, cancel, &mut |chars, elapsed| on(Live::Progress { chars, elapsed })) {
            Ok(text) => return Ok(Some(Summary { text, model: model_of(cmd) })),
            Err(e) if e.is::<Cancelled>() => return Err(e),
            Err(e) => {
                let error = format!("{e:#}").lines().next().unwrap_or("").to_string();
                on(Live::Failed { label, error });
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(cmd: &[&str], timeout: Duration, cancel: &AtomicBool, seen: &mut Vec<Option<usize>>) -> Result<String> {
        let d = tempfile::tempdir().unwrap();
        let cmd: Vec<String> = cmd.iter().map(|s| s.to_string()).collect();
        run_command(&cmd, "hello", d.path(), timeout, cancel, &mut |chars, _| seen.push(chars))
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
    fn clip_keeps_head_and_tail() {
        let long = "a".repeat(MAX_DIALOG_CHARS) + &"b".repeat(MAX_DIALOG_CHARS);
        let c = clip(&long);
        assert!(c.starts_with('a') && c.ends_with('b') && c.contains("omitted"));
        assert_eq!(model_of(&["claude".into(), "-p".into(), "--model".into(), "haiku".into()]), "haiku");
        assert_eq!(label_of(&["claude".into(), "-p".into(), "--model".into(), "haiku".into()]), "claude haiku");
        assert_eq!(label_of(&["/usr/bin/codex".into(), "exec".into()]), "codex exec");
    }
}
