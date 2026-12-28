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
/// For one answer about Claude's settings, which an older version may not give.
const SETTINGS_WAIT: Duration = Duration::from_secs(3);

/// Catalog and quota renewal share Claude's OAuth state.
pub(crate) fn lock_claude_query() -> MutexGuard<'static, ()> {
    static QUERY: Mutex<()> = Mutex::new(());
    QUERY.lock().unwrap_or_else(|error| error.into_inner())
}

/// Starts the agent in an empty working folder, so no project setup is read.
pub fn fetch(paths: &Paths, cfg: &Config, agent: AgentKind) -> Result<Vec<ModelInfo>> {
    let _claude_query = (agent == AgentKind::Claude).then(lock_claude_query);
    let binary = &cfg.agent(agent).binary;
    let cwd = tempfile::tempdir()?;
    let end = Instant::now() + LIMIT;
    let mut command = match agent {
        AgentKind::Claude => claude_query(cfg),
        AgentKind::Codex => codex_query(cfg),
        AgentKind::Agy => {
            let mut models = crate::adapters::agy::catalog::fetch(binary, cwd.path(), end)?;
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
        AgentKind::Copilot => {
            use crate::adapters::copilot::live;
            let (_, answer) = live::ask(live::query_command(binary).current_dir(cwd.path()), "models.list", end)?;
            let mut models = live::models(&answer)?;
            let (model, effort) = live::choice(paths.agent_root(agent));
            // Without a choice of the user a list with nothing but `auto` says what Copilot takes.
            let only = models.len() == 1;
            // One the subscription no longer has is no choice.
            let model = model.filter(|model| models.iter().any(|known| known.id == *model));
            set_default(&mut models, model.or_else(|| only.then(|| "auto".into())));
            for model in &mut models {
                if let Some(effort) = effort.as_ref().filter(|effort| model.efforts.contains(effort)) { model.default_effort = Some(effort.clone()); }
            }
            return Ok(models);
        }
    };
    command.current_dir(cwd.path());
    let mut models = if agent == AgentKind::Claude { claude(&mut command, end) } else { codex(&mut command, end) }?;
    ensure!(!models.is_empty(), "{} offered no models", agent.name());
    if agent == AgentKind::Codex {
        let (model, effort) = crate::config::codex_choice(paths);
        set_default(&mut models, model);
        if effort.is_some() { for model in &mut models { model.default_effort.clone_from(&effort); } }
    }
    Ok(models)
}

/// What the user has set in the agent itself comes before what the agent recommends.
fn set_default(models: &mut Vec<ModelInfo>, model: Option<String>) {
    let Some(model) = model else { return };
    let at = models.iter().position(|known| known.id == model).or_else(|| models.iter().position(|known| known.resolved == model));
    let at = at.unwrap_or_else(|| {
        models.push(ModelInfo { id: model.clone(), resolved: model.clone(), name: model, ..ModelInfo::default() });
        models.len() - 1
    });
    for (n, known) in models.iter_mut().enumerate() { known.default = n == at; }
}

pub(crate) fn claude_query(cfg: &Config) -> Command {
    let mut command = Command::new(&cfg.agent(AgentKind::Claude).binary);
    // Strict without a config: the user's MCP servers are not started for a question.
    command.args(["-p", "--input-format", "stream-json", "--output-format", "stream-json",
        "--verbose", "--strict-mcp-config", "--no-session-persistence"])
        .env_remove("FRAG_WORKSPACE");
    command
}

pub(crate) fn codex_query(cfg: &Config) -> Command {
    let mut command = Command::new(&cfg.agent(AgentKind::Codex).binary);
    command.arg("app-server").env_remove("FRAG_WORKSPACE");
    command
}

fn claude_initialize() -> Value {
    json!({"type":"control_request","request_id":"1","request":{"subtype":"initialize","hooks":{}}})
}

/// Caller holds the Claude query lock. Let the CLI finish startup and exit after EOF.
pub(crate) fn try_claude_renewal(cfg: &Config, limit: Duration) {
    let Ok(cwd) = tempfile::tempdir() else { return };
    let request = format!("{}\n", claude_initialize());
    let _ = QueryChild::output(claude_query(cfg).current_dir(cwd.path()),
        request.as_bytes(), Instant::now() + limit);
}

fn claude(command: &mut Command, end: Instant) -> Result<Vec<ModelInfo>> {
    let mut child = QueryChild::spawn(command, end)?;
    child.send(&claude_initialize())?;
    let frame = child.reply(end, |frame| frame["type"] == "control_response" && frame["response"]["request_id"] == "1")
        .context("Claude initialize failed")?;
    ensure!(frame["response"]["subtype"] == "success", "Claude rejected initialize");
    let mut models = claude_models(&frame["response"]["response"]);
    claude_defaults(&mut models, |id, request| {
        child.send(&json!({"type":"control_request","request_id":id,"request":request})).ok()?;
        let end = end.min(Instant::now() + SETTINGS_WAIT);
        let frame = child.reply(end, |frame| frame["type"] == "control_response" && frame["response"]["request_id"] == id).ok()?;
        (frame["response"]["subtype"] == "success").then(|| frame["response"]["response"]["applied"].clone())
    });
    Ok(models)
}

/// The model Claude Code takes by itself, and the effort it takes for each model, from its settings and its own
/// defaults. The changed model is only that of this process. An older Claude Code that does not answer leaves them unknown.
fn claude_defaults(models: &mut Vec<ModelInfo>, mut ask: impl FnMut(&str, Value) -> Option<Value>) {
    let Some(now) = ask("now", json!({"subtype":"get_settings"})) else { return };
    set_default(models, now["model"].as_str().map(str::to_owned));
    for (n, model) in models.iter_mut().enumerate().filter(|(_, model)| !model.efforts.is_empty()) {
        if ask(&format!("model-{n}"), json!({"subtype":"set_model","model":model.id})).is_none() { continue; }
        let Some(applied) = ask(&format!("applied-{n}"), json!({"subtype":"get_settings"})) else { return };
        if applied["model"] == model.resolved.as_str() { model.default_effort = applied["effort"].as_str().map(str::to_owned); }
    }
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

    fn ids(models: &[ModelInfo]) -> Vec<&str> { models.iter().map(|model| model.id.as_str()).collect() }

    #[test]
    fn claude_catalog_marks_the_default() {
        let mut answer = serde_json::from_str(include_str!("../tests/fixtures/claude-models-live.json")).unwrap();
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
    fn the_agents_own_settings_name_the_default() {
        let model = |id: &str, resolved: &str, default| ModelInfo { id: id.into(), resolved: resolved.into(), default, efforts: vec!["low".into(), "high".into()], ..Default::default() };
        let mut models = vec![model("opus", "claude-opus-5-6", true), model("sonnet", "claude-sonnet-5-6", false)];
        let mut current = String::from("claude-opus-5-6");
        claude_defaults(&mut models, |_, request| {
            if let Some(id) = request["model"].as_str() { current = format!("claude-{id}-5-6"); }
            Some(json!({"model": current, "effort": if current.contains("opus") { "high" } else { "low" }}))
        });
        let shown = |models: &[ModelInfo], model: &str, effort: &str| crate::live::shown_spec(&crate::live::State::Ready(models.to_vec(), 0), model, effort);
        let pair = |model: &str, effort: &str| (model.to_owned(), effort.to_owned());
        assert_eq!(shown(&models, "", ""), pair("opus-5.6", "default (high)"));
        assert_eq!(shown(&models, "sonnet", ""), pair("sonnet-5.6", "default (low)"));
        assert_eq!(shown(&models, "sonnet", "high"), pair("sonnet-5.6", "high"));
        // One that does not know the question changes nothing.
        let before = models.clone();
        claude_defaults(&mut models, |_, _| None);
        assert_eq!(models, before);
        set_default(&mut models, Some("claude-sonnet-5-6".into()));
        assert_eq!(shown(&models, "", ""), pair("sonnet-5.6", "default (low)"));
        set_default(&mut models, Some("claude-opus-4-8[1m]".into()));
        assert_eq!(shown(&models, "", ""), pair("opus-4.8[1m]", "default"));
        assert_eq!(shown(&models, "claude-haiku-4-5-20251001", ""), pair("haiku-4.5", "default"));
        assert_eq!(shown(&[], "", ""), pair("unknown", "default"));
        let without = |state| crate::live::shown_spec(&state, "", "").0;
        assert_eq!([without(crate::live::State::Loading), without(crate::live::State::Unavailable("no".into()))], ["…", "unavailable"]);
        for (id, name) in [("claude-sonnet-5", "sonnet-5"), ("gpt-6.2-sol", "gpt-6.2-sol"), ("claude-3-5-haiku-20241022", "3-5-haiku"), ("claude-", "")] {
            assert_eq!(crate::live::short_model(id), name);
        }
    }

    #[test]
    fn codex_catalog_skips_hidden_models() {
        let page = serde_json::from_str(include_str!("../tests/fixtures/codex-models-live.json")).unwrap();
        let models = codex_models(&page);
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
}
