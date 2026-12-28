//! Resolves each agent's active native home (design §3).

use crate::config::Paths;
use crate::model::AgentKind;
use crate::query_child::QueryChild;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const ACCOUNT_HELPER: &str = "omarchy-agent-account-home";
const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(2);

/// A home is an absolute path: a relative one would follow frag's current folder.
pub(crate) fn usable(value: impl AsRef<Path>) -> bool {
    value.as_ref().is_absolute()
}

/// Pure home resolution: environment wins over Omarchy account, account over default;
/// an empty or relative value counts as unset; Agy ignores both and Copilot has no accounts there.
pub fn resolve(home: &Path, agent: AgentKind, env: Option<&OsStr>, account: Option<&str>) -> PathBuf {
    match agent {
        AgentKind::Agy => home.join(".gemini"),
        AgentKind::Copilot => env.filter(|v| usable(v)).map_or_else(|| default_root(home, agent), PathBuf::from),
        AgentKind::Claude | AgentKind::Codex => {
            if let Some(value) = env.filter(|v| usable(v)) {
                return PathBuf::from(value);
            }
            if let Some(value) = account.map(str::trim).filter(|s| usable(s)) {
                return PathBuf::from(value);
            }
            default_root(home, agent)
        }
    }
}

/// The set values that resolution passes over because they are relative.
fn ignored(agent: AgentKind, env: Option<&OsStr>, account: Option<&str>) -> Vec<String> {
    let Some(variable) = env_var(agent) else { return Vec::new() };
    let account = account.map(str::trim).map(OsStr::new);
    [(variable, env), (ACCOUNT_HELPER, account)].into_iter()
        .filter_map(|(source, value)| {
            let value = value.filter(|v| !v.is_empty() && !usable(v))?;
            Some(format!("{agent}: {source} gives the relative path {}, ignored", value.to_string_lossy()))
        })
        .collect()
}

/// `ignored` for the values resolution reads now.
pub(crate) fn ignored_from_env(agent: AgentKind) -> Vec<String> {
    let Some(variable) = env_var(agent) else { return Vec::new() };
    let env = std::env::var_os(variable);
    // As in resolution, the helper is asked only when the variable gives no home.
    let account = (agent != AgentKind::Copilot && !env.as_deref().is_some_and(usable))
        .then(|| query_account_home(ACCOUNT_HELPER, agent.as_str(), ACCOUNT_TIMEOUT))
        .flatten();
    ignored(agent, env.as_deref(), account.as_deref())
}

/// Resolves an agent's active native home from the process environment and Omarchy's account
/// switcher (with a 2 s limit; any failure falls back to the default).
pub(crate) fn resolve_from_env(home: &Path, agent: AgentKind) -> PathBuf {
    let env = env_var(agent).and_then(std::env::var_os);
    if env.as_deref().is_some_and(usable) {
        return resolve(home, agent, env.as_deref(), None);
    }
    let account = match agent {
        AgentKind::Claude | AgentKind::Codex => {
            query_account_home(ACCOUNT_HELPER, agent.as_str(), ACCOUNT_TIMEOUT)
        }
        AgentKind::Agy | AgentKind::Copilot => None,
    };
    resolve(home, agent, None, account.as_deref())
}

fn env_var(agent: AgentKind) -> Option<&'static str> {
    match agent {
        AgentKind::Claude => Some("CLAUDE_CONFIG_DIR"),
        AgentKind::Codex => Some("CODEX_HOME"),
        AgentKind::Copilot => Some("COPILOT_HOME"),
        AgentKind::Agy => None,
    }
}

fn default_root(home: &Path, agent: AgentKind) -> PathBuf {
    match agent {
        AgentKind::Claude => home.join(".claude"),
        AgentKind::Codex => home.join(".codex"),
        AgentKind::Copilot => home.join(".copilot"),
        AgentKind::Agy => home.join(".gemini"),
    }
}

/// The homes of all accounts of an agent: the present one, the default one and those named after it (`~/.claude-work`).
pub(crate) fn of_accounts(paths: &Paths, agent: AgentKind) -> Vec<PathBuf> {
    let first = default_root(&paths.home, agent);
    let name = first.file_name().and_then(OsStr::to_str).unwrap_or_default().to_owned() + "-";
    let named = std::fs::read_dir(&paths.home).into_iter().flatten().flatten().map(|entry| entry.path())
        .filter(|path| path.is_dir() && path.file_name().and_then(OsStr::to_str).is_some_and(|other| other.starts_with(&name)));
    [paths.agent_root(agent).to_path_buf(), first].into_iter().chain(named).collect()
}

/// Where an agent keeps the transcripts of the present account.
pub(crate) fn transcript_folders(paths: &Paths, agent: AgentKind) -> Vec<PathBuf> {
    transcripts_in(paths.agent_root(agent), agent)
}

/// The same below any home of the agent.
pub(crate) fn transcripts_in(root: &Path, agent: AgentKind) -> Vec<PathBuf> {
    match agent {
        AgentKind::Claude => vec![root.join("projects")],
        AgentKind::Codex => vec![root.join("sessions"), root.join("archived_sessions")],
        AgentKind::Agy => vec![crate::adapters::agy::conversations(root)],
        AgentKind::Copilot => vec![crate::adapters::copilot::sessions(root)],
    }
}

/// Each transcript folder may itself be a link (Omarchy shares them between accounts), so the
/// place the file really is at counts.
pub(crate) fn in_account(paths: &Paths, agent: AgentKind, transcript: &Path) -> bool {
    let Ok(file) = transcript.canonicalize() else { return false };
    transcript_folders(paths, agent).iter().filter_map(|folder| folder.canonicalize().ok()).any(|folder| file.starts_with(folder))
}

/// Whether `transcript` is a place inside a transcript folder of any agent, by where its folders really lead to, whatever
/// stands there now.
pub(crate) fn takes_transcript(paths: &Paths, transcript: &Path) -> bool {
    use std::path::Component;
    let plain = transcript.is_absolute() && transcript.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
    let Some((folder, name)) = transcript.parent().zip(transcript.file_name()).filter(|_| plain) else { return false };
    let Ok(real) = crate::fs_safe::resolve_ancestors(folder).map(|folder| folder.join(name)) else { return false };
    AgentKind::ALL.into_iter().flat_map(|agent| transcript_folders(paths, agent))
        .filter_map(|folder| crate::fs_safe::resolve_ancestors(&folder).ok()).any(|folder| real != folder && real.starts_with(folder))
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

    #[test]
    fn a_relative_value_is_ignored_and_named() {
        let home = Path::new("/home/alice");
        let os = OsStr::new;
        assert_eq!(resolve(home, AgentKind::Claude, Some(os("rel/c")), Some("/acct/c")), PathBuf::from("/acct/c"));
        assert_eq!(resolve(home, AgentKind::Codex, Some(os("rel")), Some("also/rel")), home.join(".codex"));
        let said = ignored(AgentKind::Codex, Some(os("rel")), Some("also/rel\n"));
        assert_eq!(said.len(), 2, "{said:?}");
        assert!(said[0].contains("CODEX_HOME") && said[0].contains("rel"), "{said:?}");
        assert!(said[1].contains(ACCOUNT_HELPER) && said[1].contains("also/rel"), "{said:?}");
        assert!(ignored(AgentKind::Claude, Some(os("")), Some("  ")).is_empty());
        assert!(ignored(AgentKind::Claude, Some(os("/abs")), None).is_empty());
        assert!(ignored(AgentKind::Agy, Some(os("rel")), Some("rel")).is_empty());
    }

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
        // The script is the helper's argument and `sh` the helper: a file written a moment ago may be
        // "busy" to run while another test forks. A busy machine gets all the time it needs.
        let run = |name: &str, body: &str, limit: Duration| {
            let path = dir.path().join(name);
            fs::write(&path, format!("{body}\n")).unwrap();
            query_account_home("/bin/sh", path.to_str().unwrap(), limit)
        };
        let patient = Duration::from_secs(60);

        assert_eq!(run("ok", "printf '/home/alice/.claude-work\\n'", patient).as_deref(), Some("/home/alice/.claude-work"));
        assert_eq!(run("empty", "printf '\\n'", patient), None);
        assert_eq!(run("fail", "printf '/ignored\\n'; exit 1", patient), None);

        let missing = dir.path().join("no-such-helper").to_string_lossy().into_owned();
        assert_eq!(query_account_home(&missing, "claude", patient), None);

        let started = Instant::now();
        assert_eq!(run("slow", "exec sleep 600", Duration::from_millis(150)), None);
        assert!(started.elapsed() < patient, "it waited for the helper");
    }
}
