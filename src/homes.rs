//! Resolves each agent's active native home (design §3).

use crate::model::AgentKind;
use crate::query_child::QueryChild;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const ACCOUNT_HELPER: &str = "omarchy-agent-account-home";
const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(2);

/// Pure home resolution: environment wins over Omarchy account, account over default;
/// an empty value counts as unset; Agy ignores both.
pub fn resolve(home: &Path, agent: AgentKind, env: Option<&OsStr>, account: Option<&str>) -> PathBuf {
    match agent {
        AgentKind::Agy => home.join(".gemini"),
        AgentKind::Claude | AgentKind::Codex => {
            if let Some(value) = env.filter(|v| !v.is_empty()) {
                return PathBuf::from(value);
            }
            if let Some(value) = account.map(str::trim).filter(|s| !s.is_empty()) {
                return PathBuf::from(value);
            }
            default_root(home, agent)
        }
    }
}

/// Resolves an agent's active native home from the process environment and Omarchy's account
/// switcher (with a 2 s limit; any failure falls back to the default).
pub(crate) fn resolve_from_env(home: &Path, agent: AgentKind) -> PathBuf {
    let env = env_var(agent).and_then(std::env::var_os);
    if env.as_deref().is_some_and(|v| !v.is_empty()) {
        return resolve(home, agent, env.as_deref(), None);
    }
    let account = match agent {
        AgentKind::Claude | AgentKind::Codex => {
            query_account_home(ACCOUNT_HELPER, agent.as_str(), ACCOUNT_TIMEOUT)
        }
        AgentKind::Agy => None,
    };
    resolve(home, agent, None, account.as_deref())
}

fn env_var(agent: AgentKind) -> Option<&'static str> {
    match agent {
        AgentKind::Claude => Some("CLAUDE_CONFIG_DIR"),
        AgentKind::Codex => Some("CODEX_HOME"),
        AgentKind::Agy => None,
    }
}

fn default_root(home: &Path, agent: AgentKind) -> PathBuf {
    match agent {
        AgentKind::Claude => home.join(".claude"),
        AgentKind::Codex => home.join(".codex"),
        AgentKind::Agy => home.join(".gemini"),
    }
}

fn query_account_home(helper: &str, agent: &str, limit: Duration) -> Option<String> {
    let output = QueryChild::output(Command::new(helper).arg(agent), &[], Instant::now() + limit).ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn resolve_order() {
        let home = Path::new("/home/alice");
        let os = OsStr::new;

        // Environment wins over account and default.
        assert_eq!(
            resolve(home, AgentKind::Claude, Some(os("/env/claude")), Some("/acct/claude")),
            PathBuf::from("/env/claude"),
        );
        assert_eq!(
            resolve(home, AgentKind::Codex, Some(os("/env/codex")), Some("/acct/codex")),
            PathBuf::from("/env/codex"),
        );

        // Account wins over default when env is unset or empty.
        assert_eq!(
            resolve(home, AgentKind::Claude, None, Some("/acct/claude")),
            PathBuf::from("/acct/claude"),
        );
        assert_eq!(
            resolve(home, AgentKind::Claude, Some(os("")), Some("/acct/claude\n")),
            PathBuf::from("/acct/claude"),
        );
        assert_eq!(
            resolve(home, AgentKind::Codex, Some(os("")), Some(" /acct/codex \n")),
            PathBuf::from("/acct/codex"),
        );

        // Empty account falls back to default.
        assert_eq!(
            resolve(home, AgentKind::Claude, None, None),
            PathBuf::from("/home/alice/.claude"),
        );
        assert_eq!(
            resolve(home, AgentKind::Claude, Some(os("")), Some("")),
            PathBuf::from("/home/alice/.claude"),
        );
        assert_eq!(
            resolve(home, AgentKind::Claude, None, Some("   \n")),
            PathBuf::from("/home/alice/.claude"),
        );
        assert_eq!(
            resolve(home, AgentKind::Codex, None, None),
            PathBuf::from("/home/alice/.codex"),
        );
        assert_eq!(
            resolve(home, AgentKind::Codex, Some(os("")), Some("")),
            PathBuf::from("/home/alice/.codex"),
        );

        // Agy ignores both env and account.
        assert_eq!(
            resolve(home, AgentKind::Agy, Some(os("/env/agy")), Some("/acct/agy")),
            PathBuf::from("/home/alice/.gemini"),
        );
        assert_eq!(
            resolve(home, AgentKind::Agy, None, None),
            PathBuf::from("/home/alice/.gemini"),
        );
    }

    #[test]
    fn account_helper_handles_output_failure_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, body: &str| {
            let path = dir.path().join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            path.to_string_lossy().into_owned()
        };

        let ok = make("ok", "printf '/home/alice/.claude-work\\n'");
        assert_eq!(
            query_account_home(&ok, "claude", Duration::from_secs(2)).as_deref(),
            Some("/home/alice/.claude-work"),
        );

        let empty = make("empty", "printf '\\n'");
        assert_eq!(query_account_home(&empty, "claude", Duration::from_secs(2)), None);

        let fail = make("fail", "printf '/ignored\\n'; exit 1");
        assert_eq!(query_account_home(&fail, "claude", Duration::from_secs(2)), None);

        let missing = dir.path().join("no-such-helper").to_string_lossy().into_owned();
        assert_eq!(query_account_home(&missing, "claude", Duration::from_secs(2)), None);

        let slow = make("slow", "exec sleep 30");
        let started = Instant::now();
        assert_eq!(query_account_home(&slow, "claude", Duration::from_millis(150)), None);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
