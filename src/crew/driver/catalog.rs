//! The models an agent offers now, asked from its own process. No probe runs a model turn.

use crate::config::{Config, Paths};
use crate::live::ModelInfo;
use crate::model::AgentKind;
use crate::query_child::QueryChild;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// For the whole probe; the child's process group is killed at the end.
const LIMIT: Duration = Duration::from_secs(20);
const MAX_PAGES: usize = 20;

/// Catalog and quota renewal share Claude's OAuth state.
pub(crate) fn lock_claude_query() -> MutexGuard<'static, ()> {
    static QUERY: Mutex<()> = Mutex::new(());
    QUERY.lock().unwrap_or_else(|error| error.into_inner())
}

/// Starts the agent in frag's home with an empty working folder, so no project setup is read.
pub fn fetch(paths: &Paths, cfg: &Config, agent: AgentKind) -> Result<Vec<ModelInfo>> {
    let _claude_query = (agent == AgentKind::Claude).then(lock_claude_query);
    let binary = &cfg.agent(agent).binary;
    let cwd = tempfile::tempdir()?;
    let end = Instant::now() + LIMIT;
    let mut command = match agent {
        AgentKind::Claude => claude_query(paths, cfg),
        AgentKind::Codex => {
            let mut command = Command::new(binary);
            command.arg("app-server").env("CODEX_HOME", paths.codex_root());
            command
        }
        AgentKind::Agy => {
            let mut models = crate::adapters::agy::catalog::fetch(binary, &paths.agy_home(), cwd.path(), end)?;
            // `agy models` does not mark the default: it is the label in Agy's own settings.
            if let Some((id, effort)) = crate::config::agy_label(paths)
                .and_then(|(label, _)| crate::adapters::agy::catalog::resolve_label(&models, &label))
                && let Some(model) = models.iter_mut().find(|model| model.id == id)
            {
                (model.default, model.default_effort) = (true, effort);
            }
            ensure!(!models.is_empty(), "Agy offered no models");
            return Ok(models);
        }
    };
    command.env_remove("FRAG_WORKSPACE").current_dir(cwd.path());
    let models = if agent == AgentKind::Claude { claude(&mut command, end) } else { codex(&mut command, end) }?;
    ensure!(!models.is_empty(), "{} offered no models", agent.name());
    Ok(models)
}

fn claude_query(paths: &Paths, cfg: &Config) -> Command {
    let mut command = Command::new(&cfg.agent(AgentKind::Claude).binary);
    // Strict without a config: the user's MCP servers are not started for a question.
    command.args(["-p", "--input-format", "stream-json", "--output-format", "stream-json",
        "--verbose", "--strict-mcp-config", "--no-session-persistence"])
        .env("CLAUDE_CONFIG_DIR", paths.claude_root()).env_remove("FRAG_WORKSPACE");
    command
}

fn claude_initialize() -> Value {
    json!({"type":"control_request","request_id":"1","request":{"subtype":"initialize","hooks":{}}})
}

/// Caller holds the Claude query lock. Let the CLI finish startup and exit after EOF.
pub(crate) fn try_claude_renewal(paths: &Paths, cfg: &Config, limit: Duration) {
    let Ok(cwd) = tempfile::tempdir() else { return };
    let request = format!("{}\n", claude_initialize());
    let _ = QueryChild::output(claude_query(paths, cfg).current_dir(cwd.path()),
        request.as_bytes(), Instant::now() + limit);
}

fn claude(command: &mut Command, end: Instant) -> Result<Vec<ModelInfo>> {
    let mut child = QueryChild::spawn(command, end)?;
    child.send(&claude_initialize())?;
    let frame = child.reply(end, |frame| frame["type"] == "control_response" && frame["response"]["request_id"] == "1")
        .context("Claude initialize failed")?;
    ensure!(frame["response"]["subtype"] == "success", "Claude rejected initialize");
    Ok(claude_models(&frame["response"]["response"]))
}

fn codex(command: &mut Command, end: Instant) -> Result<Vec<ModelInfo>> {
    let mut child = QueryChild::spawn(command, end)?;
    let call = |child: &mut QueryChild, id, method, params| -> Result<Value> {
        child.send(&json!({"id":id,"method":method,"params":params}))?;
        let frame = child.reply(end, |frame| frame["id"] == id && frame.get("method").is_none())
            .with_context(|| format!("{method} did not answer"))?;
        ensure!(frame.get("error").is_none(), "{method} rejected: {}", frame["error"]["message"]);
        frame.get("result").cloned().with_context(|| format!("{method} returned no result"))
    };
    call(&mut child, 1, "initialize", json!({
        "clientInfo":{"name":"frag","version":env!("CARGO_PKG_VERSION")},
        "capabilities":{"experimentalApi":true},
    }))?;
    child.send(&json!({"method":"initialized"}))?;
    let mut models = Vec::new();
    let mut params = json!({});
    for page_id in 2..2 + MAX_PAGES {
        let page = call(&mut child, page_id, "model/list", params)?;
        models.extend(codex_models(&page));
        let Some(cursor) = page["nextCursor"].as_str() else { break };
        params = json!({"cursor":cursor});
    }
    Ok(models)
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

    /// Asks the installed agents with empty homes (no login, no turn):
    /// `cargo test live_catalogs -- --ignored --nocapture`.
    #[test]
    #[ignore = "starts the installed agents"]
    fn live_catalogs_in_empty_homes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        for agent in AgentKind::ALL {
            let started = Instant::now();
            let models = fetch(&paths, &Config::default(), agent).unwrap();
            println!("{agent} {:?}", started.elapsed());
            for model in &models { println!("  {model:?}"); }
            // An empty Agy home has no settings that name a model.
            assert_eq!(models.iter().filter(|model| model.default).count(), usize::from(agent != AgentKind::Agy));
        }
        assert!(!paths.claude_root().join("projects").exists() && !paths.codex_root().join("sessions").exists());
        let conversations = crate::adapters::agy::conversations(&paths.agy_root());
        assert!(std::fs::read_dir(conversations).map_or(true, |mut files| files.next().is_none()));
    }
}
