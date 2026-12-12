//! Models come from `agy models`, which lists one `id<TAB>label` row per model and effort. It
//! needs no login and starts no conversation. Nothing is kept in a file.

use super::command;
use crate::live::ModelInfo;
use anyhow::{Context, Result, bail};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

const EFFORTS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];

/// Runs `agy models` in frag's Agy home until `end` at most.
pub fn fetch(binary: &str, home: &Path, cwd: &Path, end: Instant) -> Result<Vec<ModelInfo>> {
    let mut child = command(binary, home).arg("models").env("NO_COLOR", "1").env_remove("FRAG_WORKSPACE").current_dir(cwd)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).process_group(0)
        .spawn().with_context(|| format!("cannot run `{binary}`"))?;
    let group = child.id() as libc::pid_t;
    let mut stdout = child.stdout.take().context("agy models has no output")?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        stdout.read_to_string(&mut text).map(|_| text)
    });
    let status = loop {
        match child.try_wait() {
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            Ok(status) => break status,
            Err(_) => break None,
        }
    };
    // SAFETY: kill(2) only sends a signal; a negative pid names the group the child leads.
    unsafe { libc::kill(-group, libc::SIGKILL); }
    let _ = child.wait();
    let Some(status) = status else { bail!("agy models timed out") };
    if !status.success() { bail!("agy models failed ({status})"); }
    let text = reader.join().ok().and_then(Result::ok).context("agy models output is not text")?;
    Ok(parse(&text))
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

/// The base model id and effort for a label Agy saves in its settings (`Gemini 4 Hydrogen (Low)`).
pub fn resolve_label(models: &[ModelInfo], label: &str) -> Option<(String, Option<String>)> {
    if let Some(model) = models.iter().find(|model| model.name == label) { return Some((model.id.clone(), None)); }
    let (name, effort) = split_label(label)?;
    let effort = effort.to_ascii_lowercase();
    let model = models.iter().find(|model| model.name == name && model.efforts.contains(&effort))?;
    Some((model.id.clone(), Some(effort)))
}

fn split_label(label: &str) -> Option<(&str, &str)> { label.strip_suffix(')')?.rsplit_once(" (") }

pub(super) fn split_variant(id: &str) -> Option<(&str, &str)> {
    let (base, effort) = id.rsplit_once('-')?;
    EFFORTS.contains(&effort).then_some((base, effort))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = include_str!("../../../tests/fixtures/crew/agy-models-live.tsv");

    #[test]
    fn groups_variants_into_models_the_driver_accepts() {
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
        for model in &models {
            let effort = model.efforts.last().map_or("", String::as_str);
            let options = super::super::acp_model_options(&model.id, effort);
            assert_eq!(options[0], ("model", model.id.clone()));
            assert_eq!(options.get(1).map(|(_, level)| level.as_str()), model.efforts.last().map(String::as_str));
        }
        // The built-in preset's Antigravity role is offered.
        assert!(models.iter().any(|m| m.id == "gemini-4-hydrogen" && m.efforts.iter().any(|e| e == "high")));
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

    #[test]
    fn a_slow_or_failing_command_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        // `sh models` runs the file named like the subcommand.
        let run = |body: &str, limit| {
            std::fs::write(dir.path().join("models"), body).unwrap();
            fetch("sh", dir.path(), dir.path(), Instant::now() + Duration::from_millis(limit))
        };
        assert_eq!(run("printf 'm-low\\tM (Low)\\n'", 5000).unwrap()[0].id, "m");
        assert!(run("exit 3", 5000).is_err());
        let started = Instant::now();
        assert!(run("sleep 60", 100).unwrap_err().to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
