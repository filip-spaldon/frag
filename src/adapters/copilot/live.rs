//! What Copilot says about its sign-in, its models and its quota: `copilot --headless --stdio`, the protocol of its SDK.
//! Nothing here runs a model or reads a token.

use crate::live::ModelInfo;
use crate::query_child::QueryChild;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::process::Command;
use std::time::Instant;

pub(crate) fn query_command(binary: &str) -> Command {
    let mut command = Command::new(binary);
    command.args(["--headless", "--stdio", "--no-auto-update", "--log-level", "none"]).env_remove("FRAG_WORKSPACE");
    command
}

/// Asks `method` once somebody is signed in.
pub(crate) fn ask(command: &mut Command, method: &str, end: Instant) -> Result<(Value, Value)> {
    let mut child = QueryChild::spawn(command, end)?;
    let mut last = 0;
    let mut call = |method: &str| -> Result<Value> {
        last += 1;
        child.send_framed(&json!({"jsonrpc":"2.0","id":last,"method":method,"params":{}}))?;
        let frame = child.reply_framed(end, |frame| frame["id"] == last && frame.get("method").is_none())
            .with_context(|| format!("Copilot did not answer {method}"))?;
        ensure!(frame["error"].is_null(), "Copilot rejected {method}: {}", frame["error"]["message"].as_str().unwrap_or("no reason"));
        Ok(frame["result"].clone())
    };
    ensure!(call("connect")?["protocolVersion"].is_u64(), OTHER);
    let who = call("auth.getStatus")?;
    ensure!(who["isAuthenticated"].is_boolean(), OTHER);
    ensure!(who["isAuthenticated"] != false, "{NOT_SIGNED_IN}");
    Ok((who, call(method)?))
}

pub(crate) const OTHER: &str = "this version of Copilot speaks another protocol; update Copilot or frag";
pub(crate) const NOT_SIGNED_IN: &str = "not signed in (run `copilot login`)";

/// The models the subscription allows. Copilot can always choose one itself: that is `auto`.
pub(crate) fn models(answer: &Value) -> Result<Vec<ModelInfo>> {
    let listed = answer["models"].as_array().context(OTHER)?.iter().filter(|model| model["policy"]["state"] != "disabled").filter_map(|model| {
        let id = model["id"].as_str().filter(|id| crate::adapters::valid_model(id) && *id != "auto")?;
        Some(ModelInfo {
            id: id.into(), resolved: id.into(), name: model["name"].as_str().unwrap_or(id).into(),
            efforts: model["supportedReasoningEfforts"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect(),
            default_effort: model["defaultReasoningEffort"].as_str().map(str::to_owned),
            ..ModelInfo::default()
        })
    });
    let auto = ModelInfo { id: "auto".into(), resolved: "auto".into(), name: "Auto".into(), description: "Copilot chooses the model".into(), ..ModelInfo::default() };
    Ok(std::iter::once(auto).chain(listed).collect())
}

/// Model and effort of the user's own settings.
pub(crate) fn choice(root: &std::path::Path) -> (Option<String>, Option<String>) {
    let settings: Value = std::fs::read(root.join("settings.json")).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default();
    let word = |key: &str| settings[key].as_str().filter(|word| crate::adapters::valid_model(word)).map(str::to_owned);
    (word("model"), word("effortLevel"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn auto_stands_before_the_models_of_the_subscription() {
        let one = models(&json!({"models": [], "auto": {"defaultTier": "balance"}})).unwrap();
        assert_eq!(one.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(), ["auto"]);
        let more = models(&json!({"models": [
            {"id": "gpt-x", "name": "GPT X", "supportedReasoningEfforts": ["low", "high"], "defaultReasoningEffort": "high"},
            {"id": "off", "name": "Off", "policy": {"state": "disabled"}}, {"id": "--bad", "name": "Bad"},
        ]})).unwrap();
        assert_eq!(more.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(), ["auto", "gpt-x"]);
        assert!(models(&json!({})).is_err());
        assert_eq!((more[1].efforts.len(), more[1].default_effort.as_deref()), (2, Some("high")));
    }

    #[test]
    fn it_asks_in_frames_and_says_who_is_not_signed_in() {
        let answers = |signed_in: Value| {
            let frame = |id: u32, result: Value| { let body = json!({"jsonrpc":"2.0","id":id,"result":result}).to_string(); format!("Content-Length: {}\r\n\r\n{body}", body.len()) };
            let news = json!({"jsonrpc":"2.0","method":"news","params":{"text":"\u{17e}\r\n\r\n"}}).to_string();
            [frame(1, json!({"protocolVersion": 4})), format!("Content-Length: {}\r\n\r\n{news}", news.len()),
                frame(2, json!({"isAuthenticated": signed_in, "login": "me"})), frame(3, json!({"models": []}))].concat()
        };
        let dir = tempfile::tempdir().unwrap();
        let ask = |text: String| {
            let file = dir.path().join("said");
            std::fs::write(&file, text).unwrap();
            super::ask(Command::new("/bin/sh").args(["-c", "cat \"$0\"; exec cat >/dev/null"]).arg(&file), "models.list", Instant::now() + Duration::from_secs(20))
        };
        assert_eq!(ask(answers(json!(true))).unwrap(), (json!({"isAuthenticated": true, "login": "me"}), json!({"models": []})));
        assert_eq!(ask(answers(json!(false))).unwrap_err().to_string(), NOT_SIGNED_IN);
        assert_eq!(ask(answers(Value::Null)).unwrap_err().to_string(), OTHER);
        assert!(ask("no frame at all\n".repeat(3000)).is_err());
    }
}
