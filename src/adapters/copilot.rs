//! GitHub Copilot CLI: its history, its command lines and what it says about itself.

pub mod live;

use super::Adapter;
use crate::model::{AgentKind, ParseOutput};
use anyhow::Result;
use std::path::{Path, PathBuf};

pub struct CopilotAdapter {
    root: PathBuf,
}

impl CopilotAdapter {
    pub fn new(root: PathBuf) -> Self { Self { root } }
}

/// One folder for each session, with `events.jsonl` in it.
pub fn sessions(root: &Path) -> PathBuf { root.join("session-state") }

impl Adapter for CopilotAdapter {
    fn kind(&self) -> AgentKind { AgentKind::Copilot }

    fn discover(&self) -> Result<Vec<PathBuf>> { let _ = sessions(&self.root); Ok(Vec::new()) }

    fn native_id_from_path(&self, _path: &Path) -> Option<String> { None }

    fn parse(&self, _path: &Path, _from: u64) -> Result<ParseOutput> { anyhow::bail!("not written yet") }
}

/// Copilot as an ACP server. Its own switch for everything (`COPILOT_ALLOW_ALL`) does not reach a role: frag sets the mode.
/// A rule given here refuses without ending the turn, which a no to a question does.
pub(crate) fn role_command(command: &mut std::process::Command, role: &crate::crew::driver::RoleStart<'_>) {
    command.args(["--acp", "--stdio", "--no-auto-update", "--no-ask-user"]).args(crate::crew::policy::ROOT.iter().map(|program| format!("--deny-tool=shell({program}:*)")));
    if role.in_crew() { command.arg(format!("--allow-tool={}", role.server())); }
    if role.def.access == crate::crew::def::Access::Read { command.arg("--deny-tool=write"); }
    if !role.def.subagents { command.arg("--excluded-tools=task"); }
    command.env_remove("COPILOT_ALLOW_ALL").env_remove("COPILOT_ASSISTED_APPROVAL");
    if !role.def.model.is_empty() { command.args(["--model", &role.def.model]); }
    if !role.def.effort.is_empty() { command.args(["--reasoning-effort", &role.def.effort]); }
}

/// Addresses the user allowed for good, as `url(<address>)`. What the user allowed for one folder stands in a file whose form
/// Copilot does not tell, so frag only knows that there is something.
pub(super) fn own_allow_rules(root: &Path) -> Vec<String> {
    let read = |name: &str| {
        let file = root.join(name);
        match std::fs::read(&file) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Value::Null),
            text => text.ok().and_then(|text| serde_json::from_slice(&text).ok()).ok_or_else(|| super::unreadable_rule(&file)),
        }
    };
    let mut rules = match read("settings.json") {
        Ok(settings) => settings["allowedUrls"].as_array().into_iter().flatten().map(|url| format!("url({})", url.as_str().unwrap_or("?"))).collect(),
        Err(unreadable) => vec![unreadable],
    };
    let kept = "permissions-config.json";
    if !matches!(read(kept), Ok(serde_json::Value::Null)) && !read(kept).is_ok_and(|all| all.as_object().is_some_and(serde_json::Map::is_empty)) {
        rules.push(super::unreadable_rule(&root.join(kept)));
    }
    rules
}
