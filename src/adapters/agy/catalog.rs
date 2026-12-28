//! Models come from `agy models`, which lists one `id<TAB>label` row per model and effort. It
//! starts no conversation, and since 1.6.4 wants a sign-in. Nothing is kept in a file.

use crate::live::ModelInfo;
use crate::query_child::QueryChild;
use anyhow::{Context, Result, ensure};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

const EFFORTS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];

pub(crate) fn models_command(binary: &str) -> Command {
    let mut command = Command::new(binary);
    command.arg("models").env("NO_COLOR", "1").env_remove("FRAG_WORKSPACE");
    command
}

/// Runs `agy models` until `end` at most.
pub fn fetch(binary: &str, cwd: &Path, end: Instant) -> Result<Vec<ModelInfo>> {
    let output = QueryChild::output(models_command(binary).current_dir(cwd), &[], end).map_err(|error| {
            let reason = if error.kind() == std::io::ErrorKind::TimedOut { "agy models timed out" } else { "agy models failed" };
            anyhow::Error::new(error).context(reason)
        })?;
    ensure!(output.status.success(), "agy models failed ({})", output.status);
    Ok(parse(std::str::from_utf8(&output.stdout).context("agy models output is not text")?))
}

/// One model per base id, in Agy's order, with the efforts it has rows for.
pub fn parse(text: &str) -> Vec<ModelInfo> {
    let mut models: Vec<ModelInfo> = Vec::new();
    for (id, label) in text.lines().filter_map(|line| line.split_once('\t')) {
        let (id, label) = (id.trim(), label.trim());
        if label.is_empty() || !crate::adapters::valid_model(id) { continue; }
        let (base, effort) = split_variant(id).map_or((id, None), |(base, effort)| (base, Some(effort)));
        let at = models.iter().position(|model| model.id == base).unwrap_or_else(|| {
            let name = if effort.is_some() { split_label(label).map_or(label, |(name, _)| name) } else { label };
            models.push(ModelInfo { id: base.into(), resolved: base.into(), name: name.into(), ..ModelInfo::default() });
            models.len() - 1
        });
        if let Some(effort) = effort.filter(|effort| !models[at].efforts.iter().any(|known| known == effort)) {
            models[at].efforts.push(effort.into());
            models[at].efforts.sort_by_key(|effort| EFFORTS.iter().position(|known| known == effort));
        }
    }
    models
}

/// The base model id and effort for a label Agy saves in its settings (`Gemini 4 Hydrogen (Low)`). Agy goes on with
/// a label it has renamed since; the id still has the words of the old one.
pub fn resolve_label(models: &[ModelInfo], label: &str) -> Option<(String, Option<String>)> {
    if let Some(model) = models.iter().find(|model| model.name == label) { return Some((model.id.clone(), None)); }
    let (name, effort) = split_label(label)?;
    let effort = effort.to_ascii_lowercase();
    let id = name.to_ascii_lowercase().replace([' ', '.'], "-");
    let offers = |model: &&ModelInfo| model.efforts.contains(&effort);
    let model = models.iter().filter(offers).find(|model| model.name == name).or_else(|| models.iter().filter(offers).find(|model| model.id == id))?;
    Some((model.id.clone(), Some(effort)))
}

fn split_label(label: &str) -> Option<(&str, &str)> { label.strip_suffix(')')?.rsplit_once(" (") }

pub(super) fn split_variant(id: &str) -> Option<(&str, &str)> {
    let (base, effort) = id.rsplit_once('-')?;
    EFFORTS.contains(&effort).then_some((base, effort))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use super::*;

    const LIVE: &str = include_str!("../../../tests/fixtures/agy-models-live.tsv");

    #[test]
    fn groups_variants_into_models() {
        let models = parse(LIVE);
        let rows: Vec<_> = models.iter().map(|m| (m.id.as_str(), m.name.as_str(), m.efforts.join(" "))).collect();
        assert_eq!(rows, [
            ("gemini-4-neon", "Gemini 4 Neon", "low medium high xhigh".to_owned()),
            ("gemini-4-carbon", "Gemini 4 Carbon", "low medium high".into()),
            ("gemini-4-hydrogen", "Gemini 4 Hydrogen", "low medium high xhigh".into()),
            ("gemini-pro-orchestrator-neon", "Orchestrator (Neon)", String::new()),
            ("gemini-pro-orchestrator", "Orchestrator (Carbon)", String::new()),
            ("gemini-pro-orchestrator-argon", "Orchestrator (Argon)", String::new()),
            ("claude-opus-5-5", "Claude Opus 5.5", "low medium high".into()),
            ("claude-sonnet-5-5", "Claude Sonnet 5.5", "low medium high".into()),
        ]);
        assert_eq!(parse("x-max\tX (Max)\nx-none\tX (None)\nx\tX\nFetching…\n")[0].efforts, ["none", "max"]);
    }

    #[test]
    fn resolves_the_labels_agy_saves() {
        let models = parse(LIVE);
        let resolve = |label| resolve_label(&models, label);
        assert_eq!(resolve("Gemini 4 Hydrogen (XHigh)"), Some(("gemini-4-hydrogen".into(), Some("xhigh".into()))));
        assert_eq!(resolve("Orchestrator (Neon)"), Some(("gemini-pro-orchestrator-neon".into(), None)));
        assert_eq!(resolve("Gemini 4 Carbon (XHigh)"), None);
        assert_eq!(resolve("gemini-4-hydrogen"), None);
        assert_eq!(resolve_label(&[], "Gemini 4 Neon (Low)"), None);
    }

    /// Agy renamed its models and kept their ids; its settings still hold the label of before.
    #[test]
    fn resolves_a_label_from_before_a_rename() {
        let models = parse("gemini-4-neon-high\tGemini Neon (High)\ngemini-4-neon-low\tGemini Neon (Low)\nclaude-opus-5-5-high\tOpus (High)\n");
        let resolve = |label| resolve_label(&models, label);
        let neon = Some(("gemini-4-neon".to_owned(), Some("high".to_owned())));
        assert_eq!((resolve("Gemini 4 Neon (High)"), resolve("Gemini Neon (High)")), (neon.clone(), neon));
        assert_eq!(resolve("Claude Opus 5.5 (High)"), Some(("claude-opus-5-5".into(), Some("high".into()))));
        assert_eq!((resolve("Gemini 4 Neon (XHigh)"), resolve("Gemini 3 Neon (High)")), (None, None));
    }

    #[test]
    fn a_slow_or_failing_command_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        // `sh models` runs the file named like the subcommand.
        let run = |body: &str, limit| {
            std::fs::write(dir.path().join("models"), body).unwrap();
            fetch("sh", dir.path(), Instant::now() + Duration::from_millis(limit))
        };
        assert_eq!(run("printf 'm-low\\tM (Low)\\n'", 5000).unwrap()[0].id, "m");
        assert!(run("exit 3", 5000).is_err());
        let started = Instant::now();
        assert!(run("sleep 60", 100).unwrap_err().to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
