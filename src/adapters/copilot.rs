//! GitHub Copilot CLI: its history (SPEC §8), its command lines and what it says about itself.

pub mod live;

use super::{Adapter, read_lines_from, valid_native_id};
use crate::curation;
use crate::markers;
use crate::model::{AgentKind, ItemKind, ParseOutput, ParsedItem, ToolCall, ToolOutput, parse_ts};
use crate::noise::{self, Class};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub struct CopilotAdapter {
    root: PathBuf,
}

impl CopilotAdapter {
    pub fn new(root: PathBuf) -> Self { Self { root } }
}

/// One folder for each session, with `events.jsonl` in it.
pub fn sessions(root: &Path) -> PathBuf { root.join("session-state") }

/// The events of a session, in its folder.
const EVENTS: &str = "events.jsonl";

/// Event types that are known and carry nothing frag uses: what Copilot keeps in the file by its
/// own schema (1.0.129).
const IGNORED_TYPES: &[&str] = &[
    "abort", "assistant.fusion_phase_completed", "assistant.fusion_phase_failed", "assistant.reasoning",
    "assistant.turn_end", "assistant.turn_start", "external_tool.requested", "hook.end", "hook.start",
    "human_response.recorded", "instruction.update", "instruction.update_delivery", "mcp.oauth_recovery_completed",
    "permission.assentDetected", "permission.carriedForward", "permission.completed", "permission.contextualAuthorization",
    "permission.messageAuthorization", "permission.messageAuthorizationDegraded", "permission.messageAuthorizationRead",
    "permission.requested", "program.execution", "program.permission_requested", "program.tool_execution_complete",
    "program.tool_execution_start", "session.autopilot_objective_changed", "session.binary_asset", "session.canvas.recorded",
    "session.canvas.removed", "session.compaction_start", "session.completion_receipt", "session.context_cleared",
    "session.error", "session.escalated", "session.escalation_reset", "session.fusion_change_checkpoint",
    "session.fusion_commit_started", "session.fusion_completed", "session.fusion_handoff", "session.fusion_resolved",
    "session.fusion_route_failed", "session.handoff", "session.info", "session.journal_link", "session.mode_changed",
    "session.mode_notice_delivered", "session.model_deselected", "session.permission_grants_recorded",
    "session.permission_recovery", "session.permissions_changed", "session.plan_changed", "session.remote_steerable_changed",
    "session.request_body_compression_disabled", "session.schedule_cancelled", "session.schedule_created",
    "session.schedule_rearmed", "session.service_tier_changed", "session.session_limits_changed", "session.task_complete",
    "session.tool_baseline", "session.tool_outcomes_recorded", "session.tool_update", "session.truncation",
    "session.usage_checkpoint", "session.warning", "session.workspace_file_changed", "skill.context_delivered",
    "skill.context_delivered_ref", "skill.invoked_ref", "subagent.completed", "subagent.configured", "subagent.deselected",
    "subagent.failed", "subagent.selected", "subagent.started", "system.message", "tool.user_requested",
    "tool_search.activated",
];

impl Adapter for CopilotAdapter {
    fn kind(&self) -> AgentKind { AgentKind::Copilot }

    fn discover(&self) -> Result<Vec<PathBuf>> {
        let entries = match std::fs::read_dir(sessions(&self.root)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        // Neither the folder nor the file may be a link.
        let mut out: Vec<PathBuf> = entries.flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path().join(EVENTS))
            .filter(|p| self.native_id_from_path(p).is_some() && std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
            .collect();
        out.sort();
        Ok(out)
    }

    fn native_id_from_path(&self, path: &Path) -> Option<String> {
        if path.file_name()? != EVENTS { return None; }
        let id = path.parent()?.file_name()?.to_str()?;
        valid_native_id(id).then(|| id.to_string())
    }

    fn parse(&self, path: &Path, from: u64) -> Result<ParseOutput> {
        let (lines, new_offset) = read_lines_from(path, from)?;
        let mut out = ParseOutput { new_offset, ..Default::default() };
        out.meta.native_id = self.native_id_from_path(path);
        for (off, line) in &lines {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                out.unknown_records += 1;
                out.broken = true;
                continue;
            };
            let ts = event["timestamp"].as_str().and_then(parse_ts);
            if let Some(ts) = ts {
                out.meta.started_at.get_or_insert(ts);
                out.meta.last_activity_at = Some(out.meta.last_activity_at.map_or(ts, |l| l.max(ts)));
            }
            // A subagent's events are no part of the main dialog.
            if event["agentId"].is_string() { continue; }
            let id = event["id"].as_str().map_or_else(|| format!("b{off}"), str::to_string);
            record(event["type"].as_str().unwrap_or(""), &event["data"], id, ts, &mut out);
        }
        // Only a name the user gave counts. Copilot's own is the first prompt, cut.
        let name = path.parent().and_then(user_name);
        out.meta.custom_title = name.is_some();
        out.meta.title = name.or_else(|| {
            if from > 0 { return None; }
            curation::title_source(&out.items).map(|t| noise::one_line(t, 80)).filter(|t| !t.is_empty())
        });
        Ok(out)
    }
}

fn record(ty: &str, data: &Value, id: String, ts: Option<i64>, out: &mut ParseOutput) {
    let text = |key: &str| data[key].as_str().filter(|text| !text.trim().is_empty()).map(str::to_string);
    let item = |source_ref: String, kind: ItemKind, text: String| ParsedItem {
        source_ref, kind, text: Some(text), tool: None, ts, starts_turn: kind == ItemKind::User,
    };
    match ty {
        "session.start" | "session.resume" => {
            folder(&data["context"], out);
            if ty == "session.start" { out.meta.start_cwd = out.meta.cwd.clone(); }
            model(&data["selectedModel"], &data["reasoningEffort"], out);
        }
        "session.context_changed" => folder(data, out),
        "session.model_change" => model(&data["newModel"], &data["reasoningEffort"], out),
        "session.auto_mode_resolved" => model(&data["chosenModel"], &Value::Null, out),
        "user.message" => {
            // `transformedContent` is what Copilot made of it for the model.
            let Some(content) = text("content") else { return };
            // Skills, other agents and autopilot write in the user's place.
            let own = data["source"].as_str().is_none_or(|source| source == "user")
                && data["agentAuthored"] != true && data["isAutopilotContinuation"] != true;
            let class = if own { noise::classify_claude(&content) } else { Class::Injected };
            out.items.push(match class {
                Class::User => item(id, ItemKind::User, noise::user_text(&content)),
                Class::Compact => item(id, ItemKind::CompactSummary, content),
                Class::Injected => item(id, ItemKind::Injected, content),
            });
        }
        "assistant.message" => {
            model(&data["model"], &Value::Null, out);
            if let Some(reasoning) = text("reasoningText") {
                out.items.push(item(format!("{id}#reasoning"), ItemKind::Reasoning, reasoning));
            }
            if let Some(content) = text("content") {
                out.items.push(item(id, ItemKind::Assistant, content));
            }
        }
        "tool.execution_start" => {
            let name = data["toolName"].as_str().unwrap_or("?");
            let args = &data["arguments"];
            let tool = ToolCall {
                call_id: data["toolCallId"].as_str().unwrap_or("").to_string(),
                name: name.to_string(),
                marker: markers::copilot_marker(name, args),
                // A custom tool takes plain text, `apply_patch` its patch.
                input: match args { Value::String(s) => s.clone(), Value::Null => String::new(), other => other.to_string() },
                output: None,
                is_error: None,
            };
            out.items.push(ParsedItem { source_ref: id, kind: ItemKind::Tool, text: None, tool: Some(tool), ts, starts_turn: false });
        }
        "tool.execution_complete" => out.outputs.push(output(data)),
        "session.compaction_complete" => {
            if let Some(tokens) = data["postCompactionTokens"].as_i64() { out.meta.context_tokens = Some(tokens); }
            if let Some(summary) = text("summaryContent") { out.items.push(item(id, ItemKind::CompactSummary, summary)); }
        }
        "session.usage_record" => {
            // The input counts what came from the cache too.
            if let Some(tokens) = data["usage"]["inputTokens"].as_i64() { out.meta.context_tokens = Some(tokens); }
        }
        "session.shutdown" => {
            if let Some(tokens) = data["currentTokens"].as_i64() { out.meta.context_tokens = Some(tokens); }
        }
        "system.notification" | "skill.invoked" => {
            if let Some(content) = text("content") { out.items.push(item(id, ItemKind::Injected, content)); }
        }
        t if IGNORED_TYPES.contains(&t) => {}
        _ => out.unknown_records += 1,
    }
}

fn folder(context: &Value, out: &mut ParseOutput) {
    if let Some(cwd) = context["cwd"].as_str().filter(|cwd| !cwd.is_empty()) {
        out.meta.cwd = Some(cwd.to_string());
    }
    if let Some(branch) = context["branch"].as_str().filter(|branch| !branch.is_empty()) {
        out.meta.git_branch = Some(branch.to_string());
    }
}

/// `auto` is no model: the one Copilot chose stays.
fn model(model: &Value, effort: &Value, out: &mut ParseOutput) {
    if let Some(model) = model.as_str().filter(|m| !m.is_empty() && *m != "auto") {
        out.meta.model = Some(model.to_string());
    }
    if let Some(effort) = effort.as_str().filter(|e| !e.is_empty()) {
        out.meta.effort = Some(effort.to_string());
    }
}

/// A failed command starts its output with `Exit code N`, as in Claude: the handoff reads it there.
fn output(data: &Value) -> ToolOutput {
    let text = data["result"]["content"].as_str().or_else(|| data["error"]["message"].as_str()).unwrap_or("");
    let code = data["shellExecution"]["exitCode"].as_i64().filter(|code| *code != 0);
    // Copilot's own lines say that it ended and what it cost: they are not what the command printed.
    let printed = text.rsplit_once("\n\n[cost: ").filter(|(_, rest)| rest.trim_end().ends_with(']')).map_or(text, |(printed, _)| printed);
    let printed = printed.trim_end();
    let printed = printed.rsplit_once('\n').map_or(("", printed), |(before, last)| (before, last));
    let printed = match printed {
        (before, last) if last.starts_with('<') && last.contains("completed with exit code") => before.to_string(),
        ("", last) => last.to_string(),
        (before, last) => format!("{before}\n{last}"),
    };
    let failed = code.is_some_and(|code| markers::failed(code, &printed));
    ToolOutput {
        call_id: data["toolCallId"].as_str().unwrap_or("").to_string(),
        output: match code {
            Some(code) if failed => format!("Exit code {code}\n{printed}"),
            _ => text.to_string(),
        },
        is_error: failed || data["success"] == false,
    }
}

/// The name in `workspace.yaml`, if the user gave it. The file is flat `key: value` lines.
fn user_name(folder: &Path) -> Option<String> {
    let text = std::fs::read_to_string(folder.join("workspace.yaml")).ok()?;
    let mut fields: Vec<(&str, String)> = Vec::new();
    for line in text.lines() {
        if line.starts_with(char::is_whitespace) {
            // A long value goes on in the next lines.
            if let Some((_, value)) = fields.last_mut() {
                if matches!(value.as_str(), "|" | "|-" | ">" | ">-") { value.clear(); }
                if !value.is_empty() { value.push(' '); }
                value.push_str(line.trim());
            }
        } else if let Some((key, value)) = line.split_once(':') {
            fields.push((key, value.trim().to_string()));
        }
    }
    let field = |name: &str| fields.iter().find(|(key, _)| *key == name).map(|(_, value)| value.as_str());
    if field("user_named") != Some("true") { return None; }
    let name = field("name")?;
    let name = if let Some(quoted) = name.strip_prefix('\'').and_then(|n| n.strip_suffix('\'')) {
        quoted.replace("''", "'")
    } else if name.starts_with('"') {
        serde_json::from_str(name).unwrap_or_else(|_| name.trim_matches('"').to_string())
    } else {
        name.to_string()
    };
    let name = noise::one_line(&name, 200);
    (!name.is_empty()).then_some(name)
}

/// Its rule knows `sudo` only as the first word of a command, not in `env sudo` or `sh -c "sudo …"`. So the system takes the way to
/// more rights from Copilot and all it starts.
#[cfg(target_os = "linux")]
fn never_root(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    let set = || {
        // SAFETY: a plain system call that takes only numbers.
        let done = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1 as libc::c_ulong, 0 as libc::c_ulong, 0 as libc::c_ulong, 0 as libc::c_ulong) };
        if done == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
    };
    // SAFETY: the hook makes one system call and allocates nothing.
    unsafe { command.pre_exec(set); }
}

/// Known limit: elsewhere only the rule and Copilot's own check hold it back.
#[cfg(not(target_os = "linux"))]
fn never_root(_: &mut std::process::Command) {}

/// Copilot as an ACP server. Its own switch for everything (`COPILOT_ALLOW_ALL`) does not reach a role: frag sets the mode.
/// A rule given here refuses without ending the turn, which a no to a question does.
pub(crate) fn role_command(command: &mut std::process::Command, role: &crate::crew::driver::RoleStart<'_>) {
    command.args(["--acp", "--stdio", "--no-auto-update", "--no-ask-user"]).args(crate::crew::policy::ROOT.iter().map(|program| format!("--deny-tool=shell({program}:*)")));
    if role.in_crew() { command.arg(format!("--allow-tool={}", role.server())); }
    if role.def.access == crate::crew::def::Access::Read { command.arg("--deny-tool=write"); }
    if !role.def.subagents { command.arg("--excluded-tools=task"); }
    never_root(command);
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "11111111-2222-4333-8444-555555555555";

    fn event(n: u32, ty: &str, data: Value) -> String {
        json!({"type": ty, "data": data, "id": format!("e{n}"), "timestamp": format!("2026-12-01T10:00:{n:02}.000Z"), "parentId": null}).to_string()
    }

    fn lines() -> Vec<String> {
        let mut sub = event(12, "assistant.message", json!({"content": "from the helper", "model": "helper-model"}));
        sub.insert_str(1, r#""agentId":"a1","#);
        vec![
            event(1, "session.start", json!({"sessionId": ID, "selectedModel": "auto", "context": {"cwd": "/w/app", "branch": "main"}})),
            event(2, "session.auto_mode_resolved", json!({"chosenModel": "small-model"})),
            event(3, "user.message", json!({"content": "build the pelican", "transformedContent": "<current_datetime>x</current_datetime>"})),
            event(4, "assistant.message", json!({"content": "", "reasoningText": "think first", "model": "small-model"})),
            event(5, "tool.execution_start", json!({"toolCallId": "c1", "toolName": "bash", "arguments": {"command": "ls\necho"}})),
            event(6, "tool.execution_complete", json!({"toolCallId": "c1", "success": true, "shellExecution": {"exitCode": 0},
                "result": {"content": "a.txt\n<shellId: 0 completed with exit code 0>"}})),
            event(7, "tool.execution_start", json!({"toolCallId": "c2", "toolName": "bash", "arguments": {"command": "cargo build"}})),
            event(8, "tool.execution_complete", json!({"toolCallId": "c2", "success": true, "shellExecution": {"exitCode": 101},
                "result": {"content": "error: no nest\n<shellId: 1 completed with exit code 101>\n\n[cost: 1% used]"}})),
            event(9, "tool.execution_start", json!({"toolCallId": "c3", "toolName": "apply_patch", "arguments": "*** Begin Patch\n*** Add File: nest.rs\n+x\n*** End Patch"})),
            event(10, "tool.execution_complete", json!({"toolCallId": "c3", "success": false, "error": {"message": "The user rejected this tool call.", "code": "rejected"}})),
            event(11, "subagent.started", json!({"toolCallId": "c4"})),
            sub,
            event(13, "session.compaction_complete", json!({"success": true, "summaryContent": "the pelican has no nest", "postCompactionTokens": 900})),
            event(14, "session.model_change", json!({"newModel": "big-model", "reasoningEffort": "high"})),
            event(15, "abort", json!({"reason": "user_initiated"})),
            event(16, "session.not_yet_invented", json!({})),
            event(17, "assistant.message", json!({"content": "The nest is missing.", "model": "big-model"})),
        ]
    }

    fn session(root: &Path, text: &str) -> PathBuf {
        let folder = sessions(root).join(ID);
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(EVENTS);
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn events_become_items() {
        let dir = tempfile::tempdir().unwrap();
        let path = session(dir.path(), &format!("{}\n{{\"type\":\"user.mess", lines().join("\n")));
        let adapter = CopilotAdapter::new(dir.path().into());
        let out = adapter.parse(&path, 0).unwrap();
        assert_eq!(out.new_offset as usize, lines().join("\n").len() + 1, "the partial line waits");
        assert_eq!((out.unknown_records, out.broken), (1, false));
        assert_eq!(out.meta.native_id.as_deref(), Some(ID));
        assert_eq!((out.meta.cwd.as_deref(), out.meta.start_cwd.as_deref(), out.meta.git_branch.as_deref()), (Some("/w/app"), Some("/w/app"), Some("main")));
        assert_eq!((out.meta.model.as_deref(), out.meta.effort.as_deref(), out.meta.context_tokens), (Some("big-model"), Some("high"), Some(900)));
        assert_eq!((out.meta.title.as_deref(), out.meta.custom_title), (Some("build the pelican"), false));
        assert_eq!(out.meta.last_activity_at.unwrap() - out.meta.started_at.unwrap(), 16_000);
        use ItemKind::*;
        let kinds: Vec<_> = out.items.iter().map(|i| (i.source_ref.as_str(), i.kind)).collect();
        assert_eq!(kinds, [("e3", User), ("e4#reasoning", Reasoning), ("e5", Tool), ("e7", Tool), ("e9", Tool), ("e13", CompactSummary), ("e17", Assistant)]);
        assert_eq!(out.items[0].text.as_deref(), Some("build the pelican"));
        let markers: Vec<_> = out.items.iter().filter_map(|i| i.tool.as_ref()).map(|t| t.marker.as_str()).collect();
        assert_eq!(markers, ["bash ls", "bash cargo build", "apply_patch nest.rs"]);
        let outputs: Vec<_> = out.outputs.iter().map(|o| (o.call_id.as_str(), o.output.as_str(), o.is_error)).collect();
        assert_eq!(outputs, [
            ("c1", "a.txt\n<shellId: 0 completed with exit code 0>", false),
            ("c2", "Exit code 101\nerror: no nest", true),
            ("c3", "The user rejected this tool call.", true),
        ]);
    }

    #[test]
    fn a_later_read_gives_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let all = lines();
        let path = session(dir.path(), &format!("{}\n", all.join("\n")));
        let adapter = CopilotAdapter::new(dir.path().into());
        let whole = adapter.parse(&path, 0).unwrap();
        for cut in [1, 5, 12] {
            std::fs::write(&path, format!("{}\n", all[..cut].join("\n"))).unwrap();
            let first = adapter.parse(&path, 0).unwrap();
            std::fs::write(&path, format!("{}\n", all.join("\n"))).unwrap();
            let rest = adapter.parse(&path, first.new_offset).unwrap();
            assert_eq!([first.items, rest.items].concat(), whole.items);
            assert_eq!([first.outputs, rest.outputs].concat(), whole.outputs);
            assert_eq!((rest.new_offset, rest.meta.native_id), (whole.new_offset, whole.meta.native_id.clone()));
            assert!(rest.meta.start_cwd.is_none());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nothing_below_a_role_gets_more_rights() {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "grep NoNewPrivs /proc/self/status"]);
        never_root(&mut command);
        assert_eq!(String::from_utf8(command.output().unwrap().stdout).unwrap(), "NoNewPrivs:\t1\n");
    }

    #[test]
    fn only_the_users_name_is_the_title() {
        let dir = tempfile::tempdir().unwrap();
        let path = session(dir.path(), &format!("{}\n", lines().join("\n")));
        let adapter = CopilotAdapter::new(dir.path().into());
        let name = |yaml: &str| {
            std::fs::write(path.with_file_name("workspace.yaml"), yaml).unwrap();
            let meta = adapter.parse(&path, 0).unwrap().meta;
            (meta.title.unwrap(), meta.custom_title)
        };
        assert_eq!(name("name: build the pe\nuser_named: false\n"), ("build the pelican".into(), false));
        for yaml in ["name: Bird's nest", "name: 'Bird''s nest'", "name: \"Bird's nest\"", "name: >-\n  Bird's\n  nest"] {
            assert_eq!(name(&format!("id: x\n{yaml}\nuser_named: true\n")), ("Bird's nest".into(), true), "{yaml}");
        }
    }

    #[test]
    fn discover_takes_session_folders_only() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = CopilotAdapter::new(dir.path().into());
        assert!(adapter.discover().unwrap().is_empty(), "nothing is there");
        let path = session(dir.path(), "");
        let root = sessions(dir.path());
        std::fs::create_dir(root.join(".session-operation-locks")).unwrap();
        std::fs::create_dir(root.join("22222222-2222-4333-8444-555555555555")).unwrap();
        std::fs::create_dir(root.join("notes")).unwrap();
        std::fs::write(root.join("notes").join(EVENTS), "").unwrap();
        // Neither a linked folder nor a linked file.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join(EVENTS), "").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("33333333-2222-4333-8444-555555555555")).unwrap();
        let linked = root.join("44444444-2222-4333-8444-555555555555");
        std::fs::create_dir(&linked).unwrap();
        std::os::unix::fs::symlink(outside.path().join(EVENTS), linked.join(EVENTS)).unwrap();
        assert_eq!(adapter.discover().unwrap(), [path.as_path()]);
        assert_eq!(adapter.native_id_from_path(&path).as_deref(), Some(ID));
        assert_eq!(adapter.native_id_from_path(&root.join("notes").join(EVENTS)), None);
    }
}
