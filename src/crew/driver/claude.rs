use super::{Answer, Applied, Driver, DriverEvent, RequestId, TurnInput, CONTROL_TIMEOUT, SHUTDOWN_GRACE, START_TIMEOUT, child_event, control_read};
use super::process::{Item, JsonChild};
use crate::adapters::{HeadlessRequest, claude::{ClaudeAdapter, headless_mcp_json, headless_system_prompt}};
use crate::config::{AgentCfg, Paths};
use super::super::{hook, model::{Access, Approvals, ContextUsage, Role}};
use crate::launch::{PrivateMcp, write_private_mcp, write_private_prompt, write_private_settings};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::process::Command;
use std::time::{Duration, Instant};

pub(super) struct ClaudeDriver {
    child: JsonChild,
    _files: Option<LaunchFiles>,
    events: VecDeque<DriverEvent>,
    pending: BTreeMap<String, Value>,
    file_tools: BTreeMap<String, String>,
    native_id: Option<String>,
    expected_resume: Option<String>,
    model: String,
    effort: String,
    active: bool,
    prompt_usage: Option<(String, u64)>,
    approvals: Option<Approvals>,
    interrupted: bool,
    /// `total_cost_usd` of the last result: a running total of this process.
    cost: f64,
}

struct LaunchFiles {
    _private: [PrivateMcp; 3],
    _plugin: Option<tempfile::TempDir>,
}

impl LaunchFiles {
    fn prepare(req: &mut HeadlessRequest, paths: &Paths) -> Result<Self> {
        let dir = paths.generated.join("claude");
        let mcp = write_private_mcp(&dir, &headless_mcp_json(req)?)?;
        let prompt = write_private_prompt(&dir, &headless_system_prompt(req)?)?;
        let home = paths.claude_root();
        // Keep auth, memory, environment, sandbox and permission rules. A settings
        // overlay alone cannot subtract hooks from the interactive settings.
        let mut settings: serde_json::Map<String, Value> =
            serde_json::from_slice(&std::fs::read(home.join("settings.json"))?)?;
        for key in ["hooks", "disableAllHooks", "statusLine", "theme", "enabledPlugins", "extraKnownMarketplaces"] {
            settings.remove(key);
        }
        let mut enabled = serde_json::Map::new();
        let inj = &mut req.injection;
        inj.plugin_dirs.clear();
        let plugin = if req.access == Access::ToolsOnly {
            None
        } else {
            let crew = hook::plugin(&dir, &inj.subagents)?;
            inj.plugin_dirs.push(crew.path().to_owned());
            // With the user settings source off, explicitly expose the synced skills.
            if home.join("skills").is_dir() {
                std::os::unix::fs::symlink(home.join("skills"), crew.path().join("skills"))?;
            }
            for installed in crate::env::claude_plugins(paths) {
                let name = installed.id.split('@').next().unwrap_or_default();
                if name == "security-guidance" {
                    if req.role == Role::Reviewer && installed.install_path.is_dir() {
                        enabled.insert(installed.id, true.into());
                    }
                } else if !installed.skills.is_empty() {
                    inj.plugin_dirs.push(hook::skill_plugin(crew.path(), inj.plugin_dirs.len(), name, &installed.skills)?);
                }
            }
            Some(crew)
        };
        settings.insert("enabledPlugins".into(), Value::Object(enabled));
        let settings = write_private_settings(&dir, &serde_json::to_string(&settings)?)?;
        inj.settings_file = Some(settings.path.clone());
        inj.mcp_config_file = Some(mcp.path.clone());
        inj.system_prompt_file = Some(prompt.path.clone());
        Ok(Self { _private: [mcp, prompt, settings], _plugin: plugin })
    }
}

impl ClaudeDriver {
    pub fn launch(mut req: HeadlessRequest, cfg: &AgentCfg, paths: &Paths) -> Result<Self> {
        let files = LaunchFiles::prepare(&mut req, paths)?;
        let mut command = ClaudeAdapter::new(paths.claude_root()).headless_command(&req, cfg)?;
        command.env("FRAG_CREW_EXECUTABLE", req.injection.frag_bin.as_ref().context("missing frag executable")?);
        let mut driver = Self::spawn(&mut command, &req.model, &req.effort, Some(files))?;
        driver.approvals = (req.grant() != crate::adapters::Grant::ReadOnly).then_some(req.approvals);
        match (&req.resume, driver.native_id()) {
            (Some(expected), Some(id)) => ensure!(id == expected, "Claude did not resume the requested session"),
            _ => driver.expected_resume = req.resume,
        }
        Ok(driver)
    }

    fn spawn(command: &mut Command, model: &str, effort: &str, files: Option<LaunchFiles>) -> Result<Self> {
        let mut driver = Self {
            child: JsonChild::spawn(command)?, _files: files, events: VecDeque::new(),
            pending: BTreeMap::new(), file_tools: BTreeMap::new(), native_id: None, expected_resume: None, model: model.into(), effort: effort.into(),
            active: false, prompt_usage: None, approvals: None, interrupted: false, cost: 0.0,
        };
        driver.control(json!({"subtype":"initialize","hooks":{}}), Some(START_TIMEOUT))?;
        Ok(driver)
    }

    fn control(&mut self, request: Value, timeout: Option<Duration>) -> Result<()> {
        let id = uuid::Uuid::new_v4().to_string();
        self.child.send(&json!({"type":"control_request","request_id":id,"request":request}))?;
        let Some(timeout) = timeout else { return Ok(()); };
        let deadline = Instant::now() + timeout;
        loop {
            let item = control_read(&mut self.child, deadline)
                .context("Claude control response timed out")?;
            match item {
                Item::Json(frame) => {
                    let response = &frame["response"];
                    if frame["type"] == "control_response" && response["request_id"] == id {
                        ensure!(response["subtype"] == "success", "Claude rejected {}", request["subtype"]);
                        return Ok(());
                    }
                    self.frame(&frame);
                }
                other => bail!("Claude closed during {}: {:?}", request["subtype"], child_event(other)),
            }
        }
    }

    fn frame(&mut self, frame: &Value) {
        if frame["type"] == "rate_limit_event" { crate::live::push(crate::model::AgentKind::Claude, &frame["rate_limit_info"]); }
        match frame["type"].as_str() {
            Some("system") if frame["subtype"] == "init" => {
                if let Some(expected) = self.expected_resume.take()
                    && frame["session_id"] != expected.as_str()
                {
                    self.events.push_back(DriverEvent::Exited { code: None, error: Some("Claude did not resume the requested session".into()) });
                    return;
                }
                if let Some(id) = frame["session_id"].as_str().filter(|id| self.native_id.as_deref() != Some(*id)) {
                    self.native_id = Some(id.into());
                    self.events.push_back(DriverEvent::Ready {
                        native_id: id.into(), model: frame["model"].as_str().unwrap_or(&self.model).into(),
                    });
                }
            }
            Some("assistant" | "user") => {
                let parent = frame["parent_tool_use_id"].as_str().map(str::to_owned);
                let message = &frame["message"];
                if frame["type"] == "assistant" && parent.is_none()
                    && let (Some(model), Some(input)) = (message["model"].as_str(), prompt_tokens(&message["usage"]))
                {
                    self.prompt_usage = Some((model.into(), input));
                }
                for block in message["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => if let Some(text) = block["text"].as_str() {
                            self.events.push_back(DriverEvent::Message(text.into()));
                        },
                        Some("tool_use") => {
                            let id = block["id"].as_str().unwrap_or_default();
                            let name = block["name"].as_str().unwrap_or("tool");
                            if !id.is_empty() && matches!(name, "Edit" | "Write")
                                && let Some(path) = block["input"]["file_path"].as_str()
                            {
                                self.file_tools.insert(id.into(), path.into());
                            }
                            self.events.push_back(DriverEvent::ToolStart {
                                id: id.into(), parent: parent.clone(), name: name.into(), summary: block["input"].to_string(),
                            });
                        }
                        Some("tool_result") => {
                            let id = block["tool_use_id"].as_str().unwrap_or_default();
                            let ok = block["is_error"] != true;
                            self.events.push_back(DriverEvent::ToolEnd {
                                id: id.into(), ok, summary: content(&block["content"]),
                            });
                            if let Some(path) = self.file_tools.remove(id) && ok {
                                self.events.push_back(DriverEvent::FileChange { tool_id: Some(id.into()),
                                    path, added: 0, removed: 0, patch: None, kind: Some(super::PatchKind::Update),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some("control_request") if frame["request"]["subtype"] == "can_use_tool" => {
                if let Some(id) = frame["request_id"].as_str() {
                    let request = &frame["request"];
                    self.pending.insert(id.into(), request.clone());
                    let tool = request["tool_name"].as_str().unwrap_or("tool");
                    if tool == "AskUserQuestion" {
                        // LIVE-CHECK: host questions expose SDK can_use_tool and updatedInput.answers.
                        let questions = &request["input"]["questions"];
                        let text = questions.as_array().into_iter().flatten()
                            .filter_map(|q| q["question"].as_str()).collect::<Vec<_>>().join("\n");
                        let options = questions[0]["options"].as_array().into_iter().flatten()
                            .filter_map(|o| o["label"].as_str().map(str::to_owned)).collect();
                        self.events.push_back(DriverEvent::Question { id: id.into(), text, options });
                    } else {
                        let input = &request["input"];
                        let edit = match tool {
                            "Edit" => input["old_string"].as_str().zip(input["new_string"].as_str()).map(|(old, new)| {
                                let tool = if input["replace_all"] == true { "Edit (all matches)" } else { tool };
                                super::PermissionEdit { tool: tool.into(), patch: None, kind: Some(super::PatchKind::Update),
                                    text_edit: Some(super::TextEdit { old: old.into(), new: new.into() }) }
                            }),
                            "Write" => Some(super::PermissionEdit { tool: tool.into(), patch: None,
                                kind: Some(super::PatchKind::Update), text_edit: None }),
                            _ => None,
                        };
                        let description = if edit.as_ref().is_some_and(|edit| edit.text_edit.is_some()) {
                            tool.to_owned()
                        } else {
                            let mut details = input.clone();
                            if let Some(fields) = details.as_object_mut() { fields.remove("file_path"); }
                            format!("{tool} {details}")
                        };
                        let kind = match tool {
                            "Read" | "Glob" | "Grep" | "LS" => Some(super::PermissionKind::Read),
                            "Bash" => Some(super::PermissionKind::Command),
                            _ => None,
                        };
                        let path = input["file_path"].as_str()
                            .or_else(|| (kind == Some(super::PermissionKind::Read)).then(|| input["path"].as_str()).flatten())
                            .map(str::to_owned);
                        self.events.push_back(DriverEvent::Permission {
                            id: id.into(), description, path,
                            edit, scope_unknown: false, kind,
                        });
                    }
                }
            }
            Some("control_cancel_request") => {
                if let Some(id) = frame["request_id"].as_str()
                    && self.pending.remove(id).is_some_and(|request| request["tool_name"] != "AskUserQuestion")
                {
                    self.events.push_back(DriverEvent::PermissionCancelled { id: id.into() });
                }
            }
            Some("rate_limit_event") if frame["rate_limit_info"]["status"] == "rejected" => {
                // LIVE-CHECK: verify authenticated quota frames and reset timestamp units.
                self.events.push_back(DriverEvent::RateLimited { resets_at: frame["rate_limit_info"]["resetsAt"].as_i64() });
            }
            Some("result") => {
                self.active = false;
                self.pending.clear();
                self.file_tools.clear();
                let usage = &frame["usage"];
                if usage.is_object() {
                    self.events.push_back(DriverEvent::Usage {
                        input: sum_tokens(usage, &["input_tokens", "cache_creation_input_tokens"]),
                        cache_read: usage["cache_read_input_tokens"].as_u64(),
                        output: usage["output_tokens"].as_u64(),
                    });
                }
                let context = self.prompt_usage.take().and_then(|(model, input)| {
                    ContextUsage::from_counts(Some(input), frame["modelUsage"][model]["contextWindow"].as_u64())
                });
                if context.is_some() || frame["subtype"] == "success" {
                    self.events.push_back(DriverEvent::ContextUsage(context));
                }
                if let Some(usd) = frame["total_cost_usd"].as_f64() {
                    let turn = (usd - self.cost).max(0.0);
                    self.cost = self.cost.max(usd);
                    self.events.push_back(DriverEvent::Cost { usd: turn });
                }
                let text = frame["result"].as_str().map(str::to_owned).unwrap_or_else(|| {
                    frame["errors"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("\n")
                });
                let lower = text.to_ascii_lowercase();
                if frame["is_error"] == true {
                    if lower.contains("rate limit") || lower.contains("usage limit") || lower.contains("quota") {
                        self.events.push_back(DriverEvent::RateLimited { resets_at: None });
                    } else if !self.interrupted {
                        let error = if text.is_empty() {
                            format!("Claude turn failed ({})", frame["subtype"].as_str().unwrap_or("unknown"))
                        } else { text };
                        self.events.push_back(DriverEvent::Exited { code: None, error: Some(error) });
                        return;
                    }
                }
                self.events.push_back(DriverEvent::TurnDone {
                    text,
                    structured: frame.get("structured_output").cloned(),
                });
            }
            _ => {}
        }
    }
}

fn content(value: &Value) -> String {
    value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string())
}

fn prompt_tokens(usage: &Value) -> Option<u64> {
    sum_tokens(usage, &["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"])
}

fn sum_tokens(usage: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().filter_map(|key| usage[key].as_u64()).reduce(u64::saturating_add)
}

impl Driver for ClaudeDriver {
    fn send(&mut self, turn: TurnInput) -> Result<()> {
        ensure!(!self.active, "Claude turn is already active");
        let content = if turn.images.is_empty() {
            json!(turn.text)
        } else {
            let mut blocks = vec![json!({"type":"text","text":turn.text})];
            for path in &turn.images {
                let (mime, data) = crate::crew::images::data(path)?;
                blocks.push(json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}));
            }
            json!(blocks)
        };
        self.child.send(&json!({"type":"user","message":{"role":"user","content":content},
            "session_id":"","parent_tool_use_id":null}))?;
        self.active = true;
        self.prompt_usage = None;
        self.interrupted = false;
        Ok(())
    }

    fn steer(&mut self, _: &str) -> Result<bool> {
        // LIVE-CHECK: stream-json can queue another user turn. In-turn steering is unverified.
        Ok(false)
    }

    fn interrupt(&mut self) -> Result<()> {
        if self.active && !self.interrupted {
            self.control(json!({"subtype":"interrupt"}), None)?;
            self.interrupted = true;
        }
        Ok(())
    }

    fn edit_tool_id(&self, request: &str) -> Option<&str> {
        let request = self.pending.get(request)?;
        if let Some(id) = request["tool_use_id"].as_str() { return Some(id); }
        let path = request["input"]["file_path"].as_str()?;
        let mut matches = self.file_tools.iter().filter(|(_, file)| *file == path);
        let (id, _) = matches.next()?;
        matches.next().is_none().then_some(id)
    }

    fn answer(&mut self, id: RequestId, answer: Answer) -> Result<()> {
        let request = self.pending.get(&id).context("unknown Claude host request")?;
        let mut input = request["input"].clone();
        let response = match answer {
            Answer::Permission(false) => json!({"behavior":"deny","message":"Permission denied by frag"}),
            Answer::Permission(true) => json!({"behavior":"allow","updatedInput":input}),
            Answer::Text(text) => {
                ensure!(request["tool_name"] == "AskUserQuestion", "Claude needs a permission decision");
                let answers: serde_json::Map<String, Value> = input["questions"].as_array().into_iter().flatten()
                    .filter_map(|q| q["question"].as_str().map(|question| (question.into(), json!(text)))).collect();
                ensure!(input.is_object(), "invalid Claude question input");
                input["answers"] = answers.into();
                json!({"behavior":"allow","updatedInput":input})
            }
        };
        self.child.ensure_running()?;
        self.child.send(&json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":response}}))?;
        if response["behavior"] == "allow" && matches!(request["tool_name"].as_str(), Some("Edit" | "Write"))
            && let (Some(tool), Some(path)) = (request["tool_use_id"].as_str(), input["file_path"].as_str())
        {
            self.file_tools.insert(tool.into(), path.into());
        }
        self.pending.remove(&id);
        Ok(())
    }

    fn set_approvals(&mut self, approvals: Approvals) -> Result<()> {
        if self.approvals == Some(approvals) { return Ok(()); }
        ensure!(matches!(self.approvals, Some(Approvals::Auto | Approvals::Bypass)) && approvals != Approvals::Ask,
            "Claude needs a fresh process to change permission prompting");
        let mode = if approvals == Approvals::Bypass { "bypassPermissions" } else { "auto" };
        // LIVE-CHECK: Phase 0 acknowledged the control with plan mode. Verify auto/bypass transitions.
        self.control(json!({"subtype":"set_permission_mode","mode":mode}), Some(CONTROL_TIMEOUT))?;
        self.approvals = Some(approvals);
        Ok(())
    }

    fn set_model(&mut self, model: &str, effort: Option<&str>) -> Result<Applied> {
        crate::adapters::validate_model_effort(Some(model), effort)?;
        ensure!(effort.is_none_or(|effort| self.effort == effort), "Claude effort requires a fresh process");
        if self.model != model {
            // LIVE-CHECK: Claude's SDK exposes this control. Phase 0 did not exercise it.
            self.control(json!({"subtype":"set_model","model":model}), Some(CONTROL_TIMEOUT))?;
            self.model = model.into();
        }
        Ok(Applied::Now)
    }

    fn native_id(&self) -> Option<&str> { self.native_id.as_deref() }

    fn poll(&mut self) -> Result<Option<DriverEvent>> {
        while self.events.is_empty() {
            match self.child.try_poll() {
                Some(Item::Json(frame)) => self.frame(&frame),
                Some(other) => return Ok(Some(child_event(other))),
                None => break,
            }
        }
        Ok(self.events.pop_front())
    }

    fn shutdown(mut self: Box<Self>) -> Result<()> { self.child.shutdown(SHUTDOWN_GRACE) }
}

#[cfg(test)]
mod tests {
    use super::*;
    include!("tests/claude.rs");
}
