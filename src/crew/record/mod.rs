//! What a job changed: the files of the project, of known places and of the paths its commands name.

pub mod paths;

use frag_privacy::{Firewall, ScanOptions, ScanPolicy};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Whether frag can bring back a file's old content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Undo {
    Yes,
    No(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: PathBuf,
    /// `A`, `M` or `D`, as in git.
    pub status: char,
    pub added: u32,
    pub removed: u32,
    /// The crew's own change: named by the agent or part of the project. The others also changed meanwhile.
    pub named: bool,
    pub undo: Undo,
}

/// A branch, tag or HEAD that points elsewhere after a job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefMove {
    pub name: String,
    pub from: Option<String>,
    pub to: Option<String>,
}

/// The one filter before any content is stored: `path` as it was named, `real` as symlinks resolve it.
pub fn store_allowed(path: &Path, real: &Path, bytes: &[u8]) -> bool {
    static FIREWALL: OnceLock<Firewall> = OnceLock::new();
    let firewall = FIREWALL.get_or_init(|| Firewall::new(ScanOptions::default()));
    !secret_name(path) && !secret_name(real) && firewall.scan(&String::from_utf8_lossy(bytes), ScanPolicy::Strict).allowed
}

fn secret_name(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    crate::fs_safe::private(path)
        || path.components().any(|c| matches!(c.as_os_str().to_str(), Some("keyrings" | "gcloud" | "secrets" | ".secrets" | "credentials")))
        || ["token", "secret", "credential"].iter().any(|part| name.contains(part))
        || [".env", "id_", "cookies"].iter().any(|start| name.starts_with(start))
        || [".key", ".pem", "_history", ".local.toml"].iter().any(|end| name.ends_with(end))
        || matches!(name.as_str(), "hosts.yml" | "auth.json" | ".netrc" | ".npmrc" | ".pypirc" | ".pgpass" | "rclone.conf")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_never_stored() {
        let dir = Path::new("/work/app");
        let refused = ["api_token.txt", "Client-Secret.json", "credentials", ".env", ".env.local", "hosts.yml", "server.key",
            "cert.PEM", "id_ed25519", "auth.json", "cookies.sqlite", "Cookies", "keyrings/login", ".netrc", ".npmrc", ".pypirc",
            ".pgpass", "rclone.conf", "gcloud/config", ".bash_history", "fish_history", "mcp.local.toml", ".git/config",
            ".ssh/config", ".claude/settings.json", ".claude.json", ".codex/config.toml", ".gemini/settings.json", ".aws/config",
            ".gnupg/x", "secrets/db.txt", ".config/frag/config.toml", ".local/share/frag/frag.db", ".local/state/frag/x"];
        for name in refused {
            let path = dir.join(name);
            assert!(!store_allowed(&path, &path, b"plain"), "{name}");
            assert!(!store_allowed(&dir.join("notes.txt"), &path, b"plain"), "a harmless name that leads to {name}");
        }
        let notes = dir.join("notes.txt");
        for name in ["notes.txt", "main.rs", ".gitignore", ".agents/skills/a/SKILL.md", "environment.md", "keyboard.lua"] {
            assert!(store_allowed(&dir.join(name), &dir.join(name), b"plain"), "{name}");
        }
        assert!(store_allowed(&notes, &notes, b"\xff\0binary"));
        assert!(!store_allowed(&notes, &notes, b"notes\nkey is sk-ant-api03-abcdef1234567890"));
        assert!(!store_allowed(&notes, &notes, b"\xff\nAPI_KEY=abcdef1234567890\n"));
    }
}
