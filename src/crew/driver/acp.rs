//! What the agents that speak the Agent Client Protocol have in common.

use super::{CONTROL_TIMEOUT, Rpc, images, rows};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Bytes of an answer that are kept, from its end: there stands what came out of the work.
pub(super) const MAX_TEXT: usize = 64 * 1024;
pub(super) const MAX_TOOL_BYTES: usize = 128 * 1024;

/// The text since the last tool.
#[derive(Default)]
pub(super) struct Words {
    text: String,
    /// The bytes that `text` has lost at its start.
    lost: usize,
}

impl Words {
    pub fn push(&mut self, text: &str) {
        self.text.push_str(text);
        let excess = self.text.ceil_char_boundary(self.text.len().saturating_sub(MAX_TEXT));
        self.text.drain(..excess);
        self.lost += excess;
    }

    pub fn is_blank(&self) -> bool { self.text.trim().is_empty() }

    /// All of it, or its end with a word about the rest.
    pub fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        match std::mem::take(&mut self.lost) {
            0 => text,
            lost => format!("[frag left out the first {lost} bytes of this answer]\n{text}"),
        }
    }
}

/// A text with its images, as a prompt carries them.
pub(super) fn blocks(text: &str, images: &[PathBuf]) -> Result<Vec<Value>> {
    let mut blocks = vec![json!({"type":"text","text":text})];
    for image in images {
        let (mime, data) = images::data(image)?;
        blocks.push(json!({"type":"image","mimeType":mime,"data":data}));
    }
    Ok(blocks)
}

/// The server with frag's tools for this role, as `session/new` and `session/load` take it. A session outside a crew has none.
pub(super) fn servers(servers: &super::RoleServers, role: &super::RoleStart<'_>) -> Value {
    if !role.in_crew() { return json!([]); }
    let crew = &servers.stdio(role)[role.server()];
    let env: Vec<_> = crew["env"].as_object().into_iter().flatten().map(|(name, value)| json!({"name":name, "value":value})).collect();
    json!([{"name":role.server(), "command":crew["command"], "args":crew["args"], "env":env}])
}

pub(super) fn apply_option(rpc: &mut Rpc, session: &str, config: &mut Value, key: &str, value: &str) -> Result<()> {
    if !current_option(config, key, value) {
        let reply = rpc.call("session/set_config_option", json!({
            "sessionId":session, "configId":key, "value":value,
        }), CONTROL_TIMEOUT)?;
        *config = reply["configOptions"].clone();
        ensure!(current_option(config, key, value), "the agent did not apply {key}={value}");
    }
    Ok(())
}

pub(super) fn current_option(config: &Value, key: &str, value: &str) -> bool {
    rows(config).any(|row| row["id"] == key && row["currentValue"] == value)
}

/// A command without the slash some versions write before its name.
pub(super) fn bare(name: &str) -> &str { name.strip_prefix('/').unwrap_or(name) }

pub(super) fn nonempty(value: &Value) -> Option<&str> { value.as_str().filter(|value| !value.is_empty()) }

pub(super) fn field_string<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| nonempty(&value[*key]))
}

pub(super) fn raw_input(tool: &Value) -> &Value {
    if tool["rawInput"].is_object() { &tool["rawInput"] } else { &tool["args"] }
}

pub(super) fn path_fields(tool: &Value) -> BTreeSet<PathBuf> {
    let input = raw_input(tool);
    rows(&tool["locations"]).filter_map(|row| nonempty(&row["path"]))
        .chain(["Path", "path", "FilePath", "TargetFile", "SearchDirectory"].into_iter()
            .filter_map(|key| nonempty(&input[key])))
        .map(PathBuf::from).collect()
}

pub(super) fn edit_paths(tool: &Value) -> BTreeSet<PathBuf> {
    let mut paths: BTreeSet<_> = rows(&tool["content"]).filter(|block| block["type"] == "diff")
        .filter_map(|block| nonempty(&block["path"])).map(PathBuf::from).collect();
    if matches!(tool["kind"].as_str(), Some("edit" | "move" | "delete")) {
        paths.extend(path_fields(tool));
        if let Some(destination) = field_string(raw_input(tool), &["Destination", "destination", "NewPath", "newPath", "To", "to"]) {
            paths.insert(destination.into());
        }
    }
    paths
}

/// Reads often name a file twice: as it was asked for, and where that really lies, as behind a link.
pub(super) fn one_file(paths: BTreeSet<PathBuf>, cwd: &Path) -> Option<PathBuf> {
    let real = |path: &PathBuf| cwd.join(path).canonicalize().ok();
    let mut all = paths.iter();
    let first = all.next()?;
    let same = paths.len() == 1 || real(first).is_some_and(|own| all.all(|path| real(path).as_ref() == Some(&own)));
    same.then(|| first.clone())
}

pub(super) fn option(options: &Value, kind: &str) -> Option<String> {
    rows(options).find(|row| row["kind"] == kind).and_then(|row| nonempty(&row["optionId"]))
        .filter(|id| id.len() <= 256).map(str::to_owned)
}

pub(super) fn cancelled() -> Value { json!({"outcome":{"outcome":"cancelled"}}) }
