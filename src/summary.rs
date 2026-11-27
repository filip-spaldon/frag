//! LLM summaries of old turns for transfers (SPEC §10.3 step 4.2). Runs a configurable command
//! with the prompt on stdin, in a frag-owned directory so no agent transcript lands in a project.

use crate::config::{Config, Paths};
use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(180);
/// Upper bound of the dialog sent to the summarizer (keeps head and tail beyond this).
const MAX_DIALOG_CHARS: usize = 350_000;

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

fn model_of(cmd: &[String]) -> String {
    cmd.iter()
        .position(|a| a == "--model" || a == "-m")
        .and_then(|i| cmd.get(i + 1).cloned())
        .unwrap_or_else(|| cmd.first().cloned().unwrap_or_default())
}

/// Runs one summary command; the prompt goes to stdin. Fails on timeout, non-zero exit or empty output.
fn run_command(cmd: &[String], prompt: &str, dir: &std::path::Path, timeout: Duration) -> Result<String> {
    let (bin, rest) = cmd.split_first().context("empty summary command")?;
    let mut c = Command::new(bin);
    c.args(rest);
    let base = std::path::Path::new(bin).file_name().and_then(|s| s.to_str()).unwrap_or("");
    if base == "claude" && !rest.iter().any(|a| a == "--no-session-persistence") {
        c.arg("--no-session-persistence");
        // Keeps Claude from creating an auto-memory dir for the summaries cwd.
        c.args(["--settings", r#"{"autoMemoryEnabled":false}"#]);
    }
    c.current_dir(dir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().with_context(|| format!("starting {bin}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let p = prompt.to_string();
    let w = std::thread::spawn(move || {
        let _ = stdin.write_all(p.as_bytes());
    });
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let ro = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let re = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let t0 = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if t0.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{bin} timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = w.join();
    let stdout = ro.join().unwrap_or_default();
    let stderr = re.join().unwrap_or_default();
    if !status.success() {
        bail!("{bin} failed ({status}): {}", stderr.trim().chars().take(300).collect::<String>());
    }
    let text = stdout.trim().to_string();
    if text.is_empty() {
        bail!("{bin} produced no output");
    }
    Ok(text)
}

/// Summarizes a dialog with the configured command, then the fallback. `None` when both fail.
pub fn summarize(dialog: &str, paths: &Paths, cfg: &Config) -> Result<Option<Summary>> {
    let dir = paths.data_dir.join("summaries");
    std::fs::create_dir_all(&dir)?;
    let p = prompt(dialog);
    for cmd in [&cfg.transfer.summary_command, &cfg.transfer.fallback_summary_command] {
        if cmd.is_empty() {
            continue;
        }
        match run_command(cmd, &p, &dir, TIMEOUT) {
            Ok(text) => return Ok(Some(Summary { text, model: model_of(cmd) })),
            Err(e) => eprintln!("frag: summary command failed: {e:#}"),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_command_with_stdin_and_fails_cleanly() {
        let d = tempfile::tempdir().unwrap();
        let ok = vec!["sh".to_string(), "-c".into(), "cat".into()];
        assert_eq!(run_command(&ok, "hello", d.path(), Duration::from_secs(5)).unwrap(), "hello");
        let bad = vec!["sh".to_string(), "-c".into(), "exit 3".into()];
        assert!(run_command(&bad, "x", d.path(), Duration::from_secs(5)).is_err());
        let slow = vec!["sh".to_string(), "-c".into(), "sleep 5".into()];
        assert!(run_command(&slow, "x", d.path(), Duration::from_millis(300)).is_err());
    }

    #[test]
    fn clip_keeps_head_and_tail() {
        let long = "a".repeat(MAX_DIALOG_CHARS) + &"b".repeat(MAX_DIALOG_CHARS);
        let c = clip(&long);
        assert!(c.starts_with('a') && c.ends_with('b') && c.contains("omitted"));
        assert_eq!(model_of(&["claude".into(), "-p".into(), "--model".into(), "haiku".into()]), "haiku");
    }
}
