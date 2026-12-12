//! The models an agent offers now, asked from its own process. No probe runs a model turn.

use super::process::{Item, JsonChild};
use super::rpc::Rpc;
use super::{SHUTDOWN_GRACE, child_event, control_read};
use crate::config::{Config, Paths};
use crate::live::ModelInfo;
use crate::model::AgentKind;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::process::Command;
use std::time::{Duration, Instant};

/// For the whole probe; the child's process group is killed at the end.
const LIMIT: Duration = Duration::from_secs(20);
const MAX_PAGES: usize = 20;

/// Starts the agent in frag's home with an empty working folder, so no project setup is read.
pub fn fetch(paths: &Paths, cfg: &Config, agent: AgentKind) -> Result<Vec<ModelInfo>> {
    let binary = &cfg.agent(agent).binary;
    let cwd = tempfile::tempdir()?;
    let mut command = match agent {
        AgentKind::Claude => {
            let mut command = Command::new(binary);
            // Strict without a config: the user's MCP servers are not started for a question.
            command.args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--strict-mcp-config"])
                .env("CLAUDE_CONFIG_DIR", paths.claude_root());
            command
        }
        AgentKind::Codex => {
            let mut command = Command::new(binary);
            command.arg("app-server").env("CODEX_HOME", paths.codex_root());
            command
        }
        AgentKind::Agy => {
            ensure!(paths.agy_root().join("antigravity-cli/antigravity-oauth-token").exists(), "not signed in (run `frag login agy`)");
            let mut command = crate::adapters::agy::command(binary, &paths.agy_home());
            command.args(["acp", "--disable-telemetry"]);
            command
        }
    };
    command.env_remove("FRAG_WORKSPACE").current_dir(cwd.path());
    let end = Instant::now() + LIMIT;
    let models = match agent {
        AgentKind::Claude => claude(&mut command, end),
        AgentKind::Codex => codex(&mut command, end),
        AgentKind::Agy => agy(&mut command, cwd.path(), end),
    }?;
    ensure!(!models.is_empty(), "{} offered no models", agent.name());
    Ok(models)
}

fn left(end: Instant) -> Duration { end.saturating_duration_since(Instant::now()) }

fn claude(command: &mut Command, end: Instant) -> Result<Vec<ModelInfo>> {
    let mut child = JsonChild::spawn(command)?;
    child.send(&json!({"type":"control_request","request_id":"1","request":{"subtype":"initialize","hooks":{}}}))?;
    loop {
        match control_read(&mut child, end).context("Claude did not answer in time")? {
            Item::Json(frame) if frame["type"] == "control_response" && frame["response"]["request_id"] == "1" => {
                ensure!(frame["response"]["subtype"] == "success", "Claude rejected initialize");
                let _ = child.shutdown(SHUTDOWN_GRACE);
                return Ok(claude_models(&frame["response"]["response"]));
            }
            Item::Json(_) => {}
            other => bail!("Claude closed: {:?}", child_event(other)),
        }
    }
}

fn codex(command: &mut Command, end: Instant) -> Result<Vec<ModelInfo>> {
    let mut rpc = Rpc::spawn(command, false)?;
    rpc.call_timeout("initialize", json!({
        "clientInfo":{"name":"frag","version":env!("CARGO_PKG_VERSION")},
        "capabilities":{"experimentalApi":true},
    }), left(end))?;
    rpc.notify("initialized", Value::Null)?;
    let mut models = Vec::new();
    let mut params = json!({});
    for _ in 0..MAX_PAGES {
        let page = rpc.call_timeout("model/list", params, left(end))?;
        models.extend(codex_models(&page));
        let Some(cursor) = page["nextCursor"].as_str() else { break };
        params = json!({"cursor":cursor});
    }
    let _ = rpc.child.shutdown(SHUTDOWN_GRACE);
    Ok(models)
}

fn agy(command: &mut Command, cwd: &std::path::Path, end: Instant) -> Result<Vec<ModelInfo>> {
    let mut rpc = Rpc::spawn(command, true)?;
    let init = rpc.call_timeout("initialize", json!({
        "protocolVersion":1,"clientCapabilities":{},
        "clientInfo":{"name":"frag","version":env!("CARGO_PKG_VERSION")},
    }), left(end))?;
    ensure!(init["protocolVersion"] == 1, "unsupported Antigravity ACP version");
    let session = rpc.call_timeout("session/new", json!({"cwd":cwd,"mcpServers":[]}), left(end))?;
    // LIVE-CHECK: whether a session without a prompt leaves a conversation file is unverified.
    // ACP has no delete, and frag never removes an agent's files by itself.
    if init["agentCapabilities"]["sessionCapabilities"]["close"].is_object() {
        let _ = rpc.call_timeout("session/close", json!({"sessionId":session["sessionId"]}), left(end).min(Duration::from_secs(2)));
    }
    let _ = rpc.child.shutdown(SHUTDOWN_GRACE);
    Ok(agy_models(&session["configOptions"]))
}

fn text(value: &Value) -> String { value.as_str().unwrap_or_default().to_owned() }

fn rows(value: &Value) -> impl Iterator<Item = &Value> { value.as_array().into_iter().flatten() }

/// `models` of the `initialize` answer. The `default` row only repeats another model: it marks
/// that one as the default, and stays a row of its own when no other resolves to the same model.
fn claude_models(response: &Value) -> Vec<ModelInfo> {
    let mut models: Vec<ModelInfo> = rows(&response["models"]).filter_map(|row| {
        let id = row["value"].as_str().filter(|id| !id.is_empty())?;
        Some(ModelInfo {
            id: id.into(), resolved: row["resolvedModel"].as_str().unwrap_or(id).into(),
            name: row["displayName"].as_str().unwrap_or(id).into(), description: text(&row["description"]),
            default: id == "default",
            efforts: rows(&row["supportedEffortLevels"]).filter_map(|e| e.as_str().map(str::to_owned)).collect(),
            default_effort: None,
        })
    }).collect();
    if let Some(at) = models.iter().position(|model| model.default)
        && let Some(same) = (0..models.len()).find(|&i| i != at && models[i].resolved == models[at].resolved)
    {
        models[same].default = true;
        models.remove(at);
    }
    models
}

/// One page of `model/list`, without the hidden models.
fn codex_models(page: &Value) -> Vec<ModelInfo> {
    rows(&page["data"]).filter(|row| row["hidden"] != true).filter_map(|row| {
        let id = row["model"].as_str().or_else(|| row["id"].as_str()).filter(|id| !id.is_empty())?;
        Some(ModelInfo {
            id: id.into(), resolved: id.into(),
            name: row["displayName"].as_str().unwrap_or(id).into(), description: text(&row["description"]),
            default: row["isDefault"] == true,
            efforts: rows(&row["supportedReasoningEfforts"]).filter_map(|e| e["reasoningEffort"].as_str().map(str::to_owned)).collect(),
            default_effort: row["defaultReasoningEffort"].as_str().map(str::to_owned),
        })
    }).collect()
}

/// `configOptions` of `session/new`: the `model` and `thought_level` selects. ACP reports the
/// thought levels for the current model only; the same list is given to every model that has one.
fn agy_models(config: &Value) -> Vec<ModelInfo> {
    let select = |id: &str| rows(config).find(|row| row["id"] == id).unwrap_or(&Value::Null);
    // ACP allows a flat list of values or groups of them.
    let values = |row: &Value| -> Vec<Value> {
        rows(&row["options"]).flat_map(|option| match option["options"].as_array() {
            Some(group) => group.clone(),
            None => vec![option.clone()],
        }).filter(|option| option["value"].as_str().is_some_and(|value| !value.is_empty())).collect()
    };
    let (model, level) = (select("model"), select("thought_level"));
    let efforts: Vec<String> = values(level).iter().map(|option| text(&option["value"])).collect();
    values(model).iter().map(|option| {
        let id = text(&option["value"]);
        let default = model["currentValue"] == option["value"];
        let leveled = crate::adapters::agy::acp_model_options(&id, "").iter().any(|(key, _)| *key == "thought_level");
        ModelInfo {
            resolved: id.clone(), name: option["name"].as_str().unwrap_or(&id).into(), description: text(&option["description"]),
            default, efforts: if leveled { efforts.clone() } else { Vec::new() },
            default_effort: level["currentValue"].as_str().filter(|_| default && leveled).map(str::to_owned), id,
        }
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value { serde_json::from_str(&super::super::test_support::fixture(name)).unwrap() }

    fn ids(models: &[ModelInfo]) -> Vec<&str> { models.iter().map(|model| model.id.as_str()).collect() }

    #[test]
    fn claude_catalog_marks_the_default() {
        let mut answer = fixture("claude-models-live.json");
        let models = claude_models(&answer);
        assert_eq!(ids(&models), ["opus", "haiku"]);
        assert_eq!(models[0], ModelInfo {
            id: "opus".into(), resolved: "claude-opus-5-5".into(), name: "Opus".into(),
            description: "Opus 5.5 · For complex work and everyday tasks".into(), default: true,
            efforts: ["low", "medium", "high", "xhigh", "max"].map(str::to_owned).into(), default_effort: None,
        });
        assert!(!models[1].default);
        // A default no other row resolves to stays.
        answer["models"][0]["resolvedModel"] = "claude-other".into();
        let models = claude_models(&answer);
        assert_eq!(ids(&models), ["default", "opus", "haiku"]);
        assert!(models[0].default && !models[1].default);
        assert!(claude_models(&Value::Null).is_empty());
    }

    #[test]
    fn codex_catalog_skips_hidden_models() {
        let models = codex_models(&fixture("codex-models-live.json"));
        assert_eq!(ids(&models), ["gpt-6.3-astra", "gpt-6.2-sol"]);
        assert!(models[0].default && !models[1].default);
        assert_eq!((models[0].name.as_str(), models[0].default_effort.as_deref()), ("GPT-6.3-Astra", Some("low")));
        assert_eq!(models[1].efforts, ["low", "medium", "high"]);
    }

    #[test]
    fn agy_catalog_reads_the_selects() {
        let models = agy_models(&fixture("agy-models-synthetic.json"));
        assert_eq!(ids(&models), ["gemini-4-neon", "gemini-4-carbon", "gemini-pro-orchestrator"]);
        assert!(models[0].default && !models[1].default);
        assert_eq!((models[0].name.as_str(), models[0].efforts.len(), models[0].default_effort.as_deref()), ("Gemini 4 Neon", 2, Some("high")));
        assert_eq!((models[1].efforts.len(), models[1].default_effort.as_deref()), (2, None));
        assert!(models[2].efforts.is_empty());
    }

    /// The whole Codex exchange against a scripted process: two pages, then the child is gone.
    #[test]
    fn codex_probe_follows_pages_and_reaps_the_child() {
        let script = r#"
read l; echo '{"id":1,"result":{}}'
read l; read l; echo '{"id":2,"result":{"data":[{"model":"a"}],"nextCursor":"p2"}}'
read l; case "$l" in *'"cursor":"p2"'*) echo '{"id":3,"result":{"data":[{"model":"b"}],"nextCursor":null}}';; esac
exec sleep 60"#;
        let started = Instant::now();
        let models = codex(Command::new("sh").args(["-c", script]), Instant::now() + Duration::from_secs(5)).unwrap();
        assert_eq!(ids(&models), ["a", "b"]);
        assert!(claude(Command::new("sh").args(["-c", "exec sleep 60"]), Instant::now() + Duration::from_millis(100)).is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// Asks the installed Claude and Codex with empty homes (no login, no turn):
    /// `cargo test live_catalogs -- --ignored --nocapture`.
    #[test]
    #[ignore = "starts the installed agents"]
    fn live_catalogs_in_empty_homes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        for agent in [AgentKind::Claude, AgentKind::Codex] {
            let started = Instant::now();
            let models = fetch(&paths, &Config::default(), agent).unwrap();
            println!("{agent} {:?}", started.elapsed());
            for model in &models { println!("  {model:?}"); }
            assert_eq!(models.iter().filter(|model| model.default).count(), 1);
        }
        assert!(!paths.claude_root().join("projects").exists() && !paths.codex_root().join("sessions").exists());
    }
}
