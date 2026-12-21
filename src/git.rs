//! Git subprocess execution with a deadline and optional cancellation.

use crate::query_child::QueryChild;
use anyhow::{Context, Result, ensure};
use std::ffi::OsStr;
use std::process::{Command, Output};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

const GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs Git and returns stdout only when the command succeeds.
pub fn run_git(mut cmd: Command, args: &[&str], paths: &[&OsStr], input: Option<&[u8]>) -> Result<Vec<u8>> {
    let output = git_output(&mut cmd, args, paths, input)?;
    let command = args.first().copied().unwrap_or("git");
    ensure!(output.status.success(), "git {command}: {}", String::from_utf8_lossy(&output.stderr).trim());
    Ok(output.stdout)
}

/// Captures Git's output with the default deadline. The caller configures the repository.
pub fn git_output(cmd: &mut Command, args: &[&str], paths: &[&OsStr], input: Option<&[u8]>) -> Result<Output> {
    git_output_until(cmd, args, paths, input, Instant::now() + GIT_TIMEOUT, None)
}

/// Stops and reaps the subprocess group when the deadline expires or cancellation is requested.
/// Use for read-only operations or private Git stores where an interrupted write is safe.
pub fn git_output_until(cmd: &mut Command, args: &[&str], paths: &[&OsStr], input: Option<&[u8]>,
                        deadline: Instant, cancelled: Option<&AtomicBool>) -> Result<Output> {
    QueryChild::output_with_limit(cmd.args(args).args(paths), input.unwrap_or_default(), deadline, cancelled, None)
        .with_context(|| format!("git {} failed", args.first().copied().unwrap_or("git")))
}

/// Drops every inherited `GIT_*` variable (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, ...): a git
/// command frag runs must see its chosen folder, not the caller's repository or index.
pub fn clear_git_env(cmd: &mut Command) {
    for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] { cmd.env_remove(key); }
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_runner_cancels_an_in_flight_child() {
        let cancelled = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let dir = tempfile::tempdir().unwrap();
            let ready = dir.path().join("ready");
            let mut command = Command::new("sh");
            command.args(["-c", "touch ready; exec sleep 60"]).current_dir(dir.path());
            let deadline = Instant::now() + Duration::from_secs(5);
            let marker = ready.clone();
            let flag = &cancelled;
            let worker = scope.spawn(move || {
                while !marker.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            let err = git_output_until(&mut command, &[], &[], None, deadline, Some(&cancelled)).unwrap_err();
            worker.join().unwrap();
            assert!(ready.exists(), "cancellation must follow the actual child startup");
            assert_eq!(err.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::Interrupted);
        });
    }

    #[test]
    fn git_repository_overrides_are_removed() {
        let mut command = Command::new("git");
        command.env("GIT_DIR", "/other").env("GIT_INDEX_FILE", "/other/index");
        clear_git_env(&mut command);
        assert!(command.get_envs().filter(|(key, _)| key.as_encoded_bytes().starts_with(b"GIT_"))
            .all(|(_, value)| value.is_none()));
    }
}
