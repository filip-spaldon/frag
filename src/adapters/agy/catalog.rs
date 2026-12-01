//! Models come from the signed-in profile's `agy models` command, which lists ID and label.

use super::command;
use crate::adapters::ModelInfo;
use crate::config::AgentCfg;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

type Catalog = BTreeMap<String, String>;

fn parse(text: &str) -> Catalog {
    text.lines()
        .filter_map(|line| {
            let (id, label) = line.split_once('\t')?;
            let (id, label) = (id.trim(), label.trim());
            (!id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
                && !label.is_empty())
            .then(|| (id.to_string(), label.to_string()))
        })
        .collect()
}

fn read(root: &Path) -> Catalog {
    fs::read_to_string(cache(root))
        .map(|text| parse(&text))
        .unwrap_or_default()
}

fn cache(root: &Path) -> std::path::PathBuf {
    root.join("antigravity-cli/cache/frag-models.tsv")
}

pub fn save(root: &Path, text: &str) -> Result<()> {
    let models = parse(text);
    if models.is_empty() {
        bail!("agy models returned no supported model entries");
    }
    let path = cache(root);
    fs::create_dir_all(path.parent().unwrap())?;
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = crate::adapters::create_private(&tmp)?;
        for (id, label) in models {
            writeln!(file, "{id}\t{label}")?;
        }
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    let _ = fs::remove_file(tmp);
    result
}

/// The TUI reads the cache without waiting for Agy's cloud connection.
pub fn refresh(root: &Path, cfg: &AgentCfg, force: bool) -> Result<bool> {
    let stamp = fs::metadata(cache(root)).and_then(|md| md.modified());
    if !force
        && stamp
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age < Duration::from_secs(6 * 3600))
    {
        return Ok(false);
    }
    let home = root.parent().context("missing Antigravity profile home")?;
    fs::create_dir_all(home)?;
    // Bound a login-required or slow query. Keep provider diagnostics off the TUI.
    let output = command("timeout", home)
        .args(["--kill-after=1s", "12s", &cfg.binary, "models"])
        .env("NO_COLOR", "1")
        .current_dir(home)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("querying Antigravity models")?;
    if !output.status.success() {
        bail!("agy models failed ({})", output.status);
    }
    save(root, std::str::from_utf8(&output.stdout)?)?;
    Ok(true)
}

/// The model id for a label Agy saves in its settings (`Gemini 4 Hydrogen (Low)`), with the
/// effort of a variant id.
pub fn id_for_label(root: &Path, label: &str) -> Option<(String, Option<String>)> {
    let (id, _) = read(root).into_iter().find(|(_, l)| l == label)?;
    let effort = split_variant(&id).map(|(_, e)| e.to_string());
    Some((id, effort))
}

fn split_variant(id: &str) -> Option<(&str, &str)> {
    let (base, effort) = id.rsplit_once('-')?;
    EFFORTS.contains(&effort).then_some((base, effort))
}

fn family_label(label: &str) -> &str {
    label
        .rsplit_once(" (")
        .filter(|(_, suffix)| {
            suffix
                .strip_suffix(')')
                .is_some_and(|e| EFFORTS.contains(&e.to_ascii_lowercase().as_str()))
        })
        .map_or(label, |(base, _)| base)
}

fn describe(id: &str, label: &str, cfg: &AgentCfg) -> ModelInfo {
    let (about, strength) = match id {
        "gemini-4-neon" => ("Frontier reasoning", 5),
        "gemini-4-carbon" => ("Complex planning and coding", 5),
        "gemini-4-hydrogen" => ("Everyday coding", 3),
        "gemini-pro-orchestrator" | "gemini-pro-orchestrator-neon" => {
            ("Separate planner and executor", 5)
        }
        _ => ("", 0),
    };
    ModelInfo {
        label: label.into(),
        about: about.into(),
        strength,
        window: cfg.context_windows.get(id).copied(),
        ..ModelInfo::named(id)
    }
}

pub(super) fn models(root: &Path, cfg: &AgentCfg) -> Vec<ModelInfo> {
    let catalog = read(root);
    let mut families = BTreeMap::new();
    for (id, label) in &catalog {
        let (family, effort) = split_variant(id).unwrap_or((id, ""));
        let info = families
            .entry(family)
            .or_insert_with(|| describe(family, family_label(label), cfg));
        if !effort.is_empty() {
            info.efforts.push(effort.to_string());
        }
    }
    for (family, info) in &mut families {
        info.efforts
            .sort_by_key(|e| EFFORTS.iter().position(|v| v == e));
        let default = if catalog.contains_key(*family) {
            info.efforts.insert(0, String::new());
            info.efforts.first()
        } else {
            info.efforts
                .iter()
                .find(|e| e.as_str() == "medium")
                .or_else(|| info.efforts.first())
        };
        info.default_effort = default.cloned();
    }
    let default_efforts = if families.len() == 1 {
        let mut efforts = families.values().next().unwrap().efforts.clone();
        if efforts.first().is_none_or(|e| !e.is_empty()) {
            efforts.insert(0, String::new());
        }
        efforts
    } else {
        vec![String::new()]
    };
    if !cfg.models.is_empty() {
        families.retain(|id, _| cfg.models.iter().any(|wanted| wanted == id));
        for id in &cfg.models {
            families.entry(id).or_insert_with(|| {
                let mut info =
                    describe(id, catalog.get(id).map_or(id.as_str(), String::as_str), cfg);
                if let Some((_, effort)) = split_variant(id) {
                    info.efforts.push(effort.into());
                    info.default_effort = Some(effort.into());
                }
                info
            });
        }
    }
    let mut list = vec![ModelInfo {
        label: "Agy default".into(),
        efforts: default_efforts,
        about: "Use the model selected in Antigravity".into(),
        ..ModelInfo::named("")
    }];
    list.extend(families.into_values());
    list
}

/// Keep the concrete variant carried by a picker even if a refresh replaces the catalog.
pub fn pin(info: &ModelInfo, effort: &str) -> String {
    if !info.id.is_empty()
        && !effort.is_empty()
        && split_variant(&info.id).is_none()
        && info.efforts.iter().any(|e| e == effort)
    {
        format!("{}-{effort}", info.id)
    } else {
        info.id.clone()
    }
}

/// Translate an effort slider selection to the exact model ID the local CLI reported.
pub(super) fn selection(root: &Path, model: &str, effort: &str) -> (String, bool) {
    if split_variant(model).is_some_and(|(_, rate)| rate == effort)
        || model.starts_with("gemini-pro-orchestrator")
    {
        return (model.into(), true);
    }
    let catalog = read(root);
    if !model.is_empty() {
        let variant = format!("{model}-{effort}");
        if !effort.is_empty() && catalog.contains_key(&variant) {
            return (variant, true);
        }
        if !catalog.contains_key(model) && effort.is_empty() {
            for effort in ["medium", "low", "high", "xhigh", "max"] {
                let variant = format!("{model}-{effort}");
                if catalog.contains_key(&variant) {
                    return (variant, true);
                }
            }
        }
    }
    (model.to_string(), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn groups_catalog_efforts_and_passes_the_exact_model() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), "other output\ngemini-4-hydrogen-high\tGemini 4 Hydrogen (High)\ngemini-4-hydrogen-medium\tGemini 4 Hydrogen (Medium)\n").unwrap();
        let all = models(dir.path(), &crate::config::AgentsCfg::default().agy);
        assert_eq!(all.len(), 2);
        let family = &all[1];
        assert_eq!(family.label, "Gemini 4 Hydrogen");
        assert_eq!(family.efforts, ["medium", "high"]);
        assert_eq!(family.default_effort.as_deref(), Some("medium"));
        assert_eq!(
            selection(dir.path(), &family.id, "high"),
            ("gemini-4-hydrogen-high".into(), true)
        );
    }
}
