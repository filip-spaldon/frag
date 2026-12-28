//! Fixtures follow the keys the agents of today use (design §3, spike results); no real home is read.

use super::*;
use std::os::unix::fs::MetadataExt;

const CLAUDE_JSON: &str = r#"{
  "numStartups": 214,
  "installMethod": "native",
  "autoUpdates": false,
  "tipsHistory": {
    "new-user-warmup": 3,
    "shift-enter": 210
  },
  "firstStartTime": "2026-02-03T08:15:42.001Z",
  "costThreshold": 1.50,
  "projects": {
    "/home/u/Projects/app": {
      "allowedTools": [],
      "mcpServers": {},
      "hasTrustDialogAccepted": true,
      "lastCost": 0.10
    }
  },
  "mcpServers": {
    "github": {
      "type": "http",
      "url": "https://example.com/mcp",
      "headers": { "Authorization": "Bearer neighbour-secret" }
    }
  },
  "userID": "0a1b2c"
}
"#;

const CLAUDE_SETTINGS: &str = r#"{
  "$schema": "https://json.schemastore.org/claude-code-settings.json",
  "permissions": {
    "defaultMode": "auto",
    "allow": [
      "Bash(git status:*)",
      "WebSearch"
    ],
    "deny": ["Read(./.env)"]
  },
  "statusLine": { "type": "command", "command": "~/bin/line \"x\"" },
  "enabledPlugins": {}
}
"#;

const CODEX_CONFIG: &str = r#"# my Codex
model = "gpt-6"   # the big one
model_reasoning_effort = "high"

[features]
web_search = true # on

# servers
[mcp_servers.docs]
command = "docs-mcp"
args = [ "--stdio", ]

[mcp_servers.docs.env]
TOKEN = "neighbour-secret"

[projects."/home/u/Projects/app"]
trust_level = "trusted"
# the end
"#;

const AGY_SETTINGS: &str = r#"{
  "model": "Gemini 4 Neon (High)",
  "permissions": {
    "allow": [
      "command(git status)"
    ]
  },
  "trustedWorkspaces": [
    "/home/u/Projects/app"
  ]
}
"#;

const AGY_SKILLS: &str = r#"{"entries":[{"path":"~/dotfiles/skills"}]}"#;

struct Home {
    dir: tempfile::TempDir,
    paths: Paths,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = Home { paths: Paths::with_home(dir.path()), dir };
        home.put(".claude.json", CLAUDE_JSON);
        home.put(".claude/settings.json", CLAUDE_SETTINGS);
        home.put(".codex/config.toml", CODEX_CONFIG);
        home.put(".gemini/antigravity-cli/settings.json", AGY_SETTINGS);
        home.put(".gemini/config/mcp_config.json", "");
        home.put(".gemini/config/skills.json", AGY_SKILLS);
        home.put(".copilot/settings.json", "{}\n");
        home.put(".agents/AGENTS.md", "# Rules\n");
        home.put(".agents/skills/review/SKILL.md", "---\nname: review\n---\n");
        home.put(".agents/skills/notes.md", "no skill\n");
        home
    }

    fn at(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn put(&self, rel: &str, text: &str) {
        fs::create_dir_all(self.at(rel).parent().unwrap()).unwrap();
        fs::write(self.at(rel), text).unwrap();
    }

    fn text(&self, rel: &str) -> String {
        fs::read_to_string(self.at(rel)).unwrap()
    }

    fn json(&self, rel: &str) -> Value {
        serde_json::from_str(&self.text(rel)).unwrap()
    }

    fn plan(&self) -> SetupPlan {
        plan(&self.paths, &AgentKind::ALL, false).unwrap()
    }

    fn setup(&self) -> SetupPlan {
        let plan = self.plan();
        apply(&self.paths, &plan).unwrap();
        plan
    }

    fn undo(&self) -> SetupPlan {
        let plan = plan(&self.paths, &AgentKind::ALL, true).unwrap();
        apply(&self.paths, &plan).unwrap();
        plan
    }

    /// Every entry below the home: content or link target, mode, inode and time of the last change.
    fn tree(&self) -> BTreeMap<PathBuf, (Vec<u8>, u32, u64, i64)> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, (Vec<u8>, u32, u64, i64)>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).unwrap();
                let content = if meta.is_symlink() {
                    fs::read_link(&path).unwrap().into_os_string().into_encoded_bytes()
                } else if meta.is_dir() {
                    walk(&path, out);
                    Vec::new()
                } else {
                    fs::read(&path).unwrap()
                };
                out.insert(path, (content, meta.mode(), meta.ino(), if meta.is_dir() { 0 } else { meta.ctime_nsec() }));
            }
        }
        let mut out = BTreeMap::new();
        walk(self.dir.path(), &mut out);
        out
    }

    /// Contents and modes without backups, for comparing before setup with after undo.
    fn kept(&self) -> BTreeMap<PathBuf, (Vec<u8>, u32)> {
        let own = self.paths.state_dir.parent().unwrap().parent().unwrap();
        self.tree()
            .into_iter()
            .filter(|(path, _)| !path.to_string_lossy().contains(".bak.") && !path.starts_with(own))
            .map(|(path, (content, mode, ..))| (path, (content, mode)))
            .collect()
    }
}

/// The lines of `old` all stand in `new`, in order; a comma at the end may be new.
fn keeps_lines(old: &str, new: &str) {
    let mut lines = new.lines();
    for line in old.lines() {
        assert!(lines.any(|l| l == line || l.strip_suffix(',') == Some(line)), "lost {line:?} in\n{new}");
    }
}

fn exe() -> String {
    crate::launch::frag_exe().unwrap().to_str().unwrap().into()
}

#[test]
fn setup_changes_only_its_keys() {
    let home = Home::new();
    // A second home state: a server that is already there.
    let servers = "{\n  \"mcpServers\": {\n    \"files\": { \"command\": \"files-mcp\", \"disabled\": true }\n  }\n}\n";
    home.put(".gemini/config/mcp_config.json", servers);
    home.setup();

    let server = |v: &Value| (v["command"].clone(), v["args"].clone());
    let ours = (json!(exe()), json!(["mcp"]));
    let read = |rule: fn(&str) -> String| READ_TOOLS.map(rule).to_vec();

    let mut all = home.json(".claude.json");
    keeps_lines(CLAUDE_JSON, &home.text(".claude.json"));
    let frag = all["mcpServers"].as_object_mut().unwrap().remove("frag").unwrap();
    assert_eq!(server(&frag), ours);
    assert_eq!(frag["type"], "stdio");
    assert_eq!(all, serde_json::from_str::<Value>(CLAUDE_JSON).unwrap());

    let mut all = home.json(".claude/settings.json");
    keeps_lines(CLAUDE_SETTINGS, &home.text(".claude/settings.json"));
    assert_eq!(all.as_object_mut().unwrap().remove("autoMemoryDirectory").unwrap(), "~/.agents/memory");
    let allow = all["permissions"]["allow"].as_array_mut().unwrap();
    assert_eq!(allow.split_off(2), read(|t| format!("mcp__frag__{t}")));
    assert_eq!(all, serde_json::from_str::<Value>(CLAUDE_SETTINGS).unwrap());

    let text = home.text(".codex/config.toml");
    keeps_lines(CODEX_CONFIG, &text);
    let mut all: Value = toml::from_str(&text).unwrap();
    assert_eq!(server(&all["mcp_servers"].as_object_mut().unwrap().remove("frag").unwrap()), ours);
    assert_eq!(all["features"].as_object_mut().unwrap().remove("memories").unwrap(), false);
    assert_eq!(all, toml::from_str::<Value>(CODEX_CONFIG).unwrap());

    let mut all = home.json(".gemini/antigravity-cli/settings.json");
    keeps_lines(AGY_SETTINGS, &home.text(".gemini/antigravity-cli/settings.json"));
    let allow = all["permissions"]["allow"].as_array_mut().unwrap();
    assert_eq!(allow.split_off(1), read(|t| format!("mcp(frag/{t})")));
    assert_eq!(all, serde_json::from_str::<Value>(AGY_SETTINGS).unwrap());

    let mut all = home.json(".gemini/config/mcp_config.json");
    keeps_lines(servers, &home.text(".gemini/config/mcp_config.json"));
    assert_eq!(server(&all["mcpServers"].as_object_mut().unwrap().remove("frag").unwrap()), ours);
    assert_eq!(all, serde_json::from_str::<Value>(servers).unwrap());

    // An empty file, as Agy leaves it, counts as `{}`.
    home.undo();
    home.put(".gemini/config/mcp_config.json", "");
    home.setup();
    assert_eq!(server(&home.json(".gemini/config/mcp_config.json")["mcpServers"]["frag"]), ours);
}

#[test]
fn setup_is_idempotent() {
    let home = Home::new();
    assert!(!home.plan().is_empty());
    home.setup();
    let before = home.tree();
    let again = home.setup();
    assert!(again.is_empty() && again.changes.is_empty(), "{:?}", again.changes);
    assert!(again.links.iter().all(|(_, _, state)| *state == LinkState::AlreadyOurs));
    assert_eq!(home.tree(), before);
}

#[test]
fn undo_restores_the_bytes() {
    let home = Home::new();
    fs::remove_file(home.at(".gemini/config/skills.json")).unwrap();
    fs::remove_file(home.at(".claude/settings.json")).unwrap();
    fs::set_permissions(home.at(".codex/config.toml"), fs::Permissions::from_mode(0o640)).unwrap();
    let before = home.kept();
    home.setup();
    assert_ne!(home.kept(), before);
    assert!(home.at(".claude/skills/review").is_symlink());
    home.undo();
    assert_eq!(home.kept(), before);
    assert!(!home.paths.state_dir.join("setup.json").exists());
    assert!(plan(&home.paths, &AgentKind::ALL, true).unwrap().is_empty());
}

#[test]
fn undo_brings_back_what_setup_replaced() {
    let home = Home::new();
    home.put(".claude/settings.json", "{\n  \"autoMemoryDirectory\": \"~/notes\",\n  \"permissions\": { }\n}\n");
    home.put(".claude.json", "{\"mcpServers\":{\"frag\":{\"command\":\"/old/frag\",\"args\":[\"mcp\",\"--session\",\"x\"]}}}");
    home.put(".codex/config.toml", "[mcp_servers.frag] # mine\ncommand = \"old\"\n[mcp_servers.frag.env]\nA = \"1\"\n\n[features]\nmemories = true # yes\n");
    let before = home.kept();
    home.setup();
    assert_eq!(home.json(".claude/settings.json")["autoMemoryDirectory"], "~/.agents/memory");
    assert!(AgentKind::ALL.iter().all(|&agent| registered(&home.paths, agent)));
    home.undo();
    assert_eq!(home.kept(), before);
}

#[test]
fn a_key_the_user_changed_later_is_not_undone() {
    let home = Home::new();
    home.setup();
    let edit = |rel: &str, from: &str, to: &str| {
        let text = home.text(rel);
        assert!(text.contains(from), "{from:?} in {text}");
        home.put(rel, &text.replacen(from, to, 1));
    };
    edit(".claude/settings.json", "\"~/.agents/memory\"", "\"~/mine\"");
    edit(".claude/settings.json", "\"WebSearch\"", "\"WebSearch\",\n      \"WebFetch\"");
    edit(".codex/config.toml", "args = [\"mcp\"]", "args = [\"mcp\"]\nstartup_timeout_sec = 30");
    edit(".codex/config.toml", "web_search = true", "web_search = false");
    home.put(".gemini/config/skills.json", r#"{"entries": []}"#);
    let undone = home.undo();

    let settings = home.json(".claude/settings.json");
    assert_eq!(settings["autoMemoryDirectory"], "~/mine");
    assert_eq!(settings["permissions"]["allow"], json!(["Bash(git status:*)", "WebSearch", "WebFetch"]));
    let codex: Value = toml::from_str(&home.text(".codex/config.toml")).unwrap();
    assert_eq!(codex["mcp_servers"]["frag"]["startup_timeout_sec"], 30);
    assert_eq!(codex["features"], json!({"web_search": false}));
    assert_eq!(home.text(".gemini/config/skills.json"), r#"{"entries": []}"#);
    assert_eq!(home.text(".claude.json"), CLAUDE_JSON);

    let told: Vec<String> = show(&home.paths, &undone).into_iter().map(|(_, line)| line).collect();
    let told = told.join("\n");
    assert!(told.contains("autoMemoryDirectory was changed after setup and stays"), "{told}");
    assert!(told.contains("mcp_servers.frag was changed after setup and stays"), "{told}");
}

#[test]
fn a_new_frag_path_replaces_the_old_one_and_undo_still_reaches_the_start() {
    let home = Home::new();
    let before = home.kept();
    home.setup();
    let files = [".claude.json", ".codex/config.toml", ".gemini/config/mcp_config.json", ".copilot/mcp-config.json", ".local/state/frag/setup.json"];
    for rel in files {
        let text = home.text(rel);
        assert!(text.contains(&exe()), "{rel}");
        home.put(rel, &text.replace(&exe(), "/gone/bin/frag"));
    }
    assert!(!registered(&home.paths, AgentKind::Codex), "the program is not there any more");
    assert_eq!(home.setup().changes.len(), files.len());
    assert!(registered(&home.paths, AgentKind::Codex));
    home.undo();
    assert_eq!(home.kept(), before);
}

#[test]
fn a_file_changed_between_plan_and_apply_is_refused() {
    let home = Home::new();
    let plan = home.plan();
    let changed = CLAUDE_JSON.replace("214", "215");
    home.put(".claude.json", &changed);
    let before = home.tree();
    let error = format!("{:#}", apply(&home.paths, &plan).unwrap_err());
    assert!(error.contains(".claude.json changed meanwhile"), "{error}");
    assert_eq!(home.tree(), before, "nothing is written, also not to the other files");

    // The last look comes right before the rename: the first one alone would miss a later change.
    let change = plan.changes.iter().find(|c| c.path.ends_with(".claude.json")).unwrap();
    assert!(write(&home.paths, change).is_err());
    assert_eq!(home.text(".claude.json"), changed);
    assert_eq!(home.kept().len(), before.keys().filter(|p| !p.to_string_lossy().contains(".bak.")).count(), "no file is left beside it");

    // A file that was not there and is now.
    fs::remove_file(home.at(".gemini/config/skills.json")).unwrap();
    let plan = home.plan();
    home.put(".gemini/config/skills.json", AGY_SKILLS);
    assert!(apply(&home.paths, &plan).is_err());
    assert_eq!(home.text(".gemini/config/skills.json"), AGY_SKILLS);
}

#[test]
fn every_written_file_has_a_backup() {
    let home = Home::new();
    fs::remove_file(home.at(".gemini/config/skills.json")).unwrap();
    for undo in [false, true] {
        let plan = plan(&home.paths, &AgentKind::ALL, undo).unwrap();
        assert!(plan.changes.len() > 5);
        let old = home.tree();
        apply(&home.paths, &plan).unwrap();
        for change in &plan.changes {
            let name = format!("{}.bak.", change.path.file_name().unwrap().to_str().unwrap());
            let new: Vec<PathBuf> = home.tree().into_keys()
                .filter(|p| !old.contains_key(p) && p.parent() == change.path.parent() && p.file_name().unwrap().to_str().unwrap().starts_with(&name))
                .collect();
            match &change.before {
                Some(before) => {
                    assert_eq!(new.len(), 1, "{:?}", change.path);
                    assert_eq!(&fs::read_to_string(&new[0]).unwrap(), before);
                    assert_eq!(fs::metadata(&new[0]).unwrap().mode() & 0o777, 0o600, "it may hold logins");
                }
                None => assert!(new.is_empty()),
            }
        }
    }
}

#[test]
fn apply_touches_no_path_outside_its_plan() {
    let home = Home::new();
    for undo in [false, true] {
        let plan = plan(&home.paths, &AgentKind::ALL, undo).unwrap();
        let before = home.tree();
        apply(&home.paths, &plan).unwrap();
        let after = home.tree();
        let state = &home.paths.state_dir;
        let planned = |path: &Path| {
            let own = path.to_string_lossy();
            plan.changes.iter().any(|c| c.path == path || own.starts_with(&format!("{}.bak.", c.path.display())))
                || plan.links.iter().any(|(link, _, state)| link == path && *state != LinkState::Foreign)
                || plan.dirs.iter().any(|dir| dir == path)
                || state.starts_with(path)
        };
        let touched: Vec<_> = before.keys().chain(after.keys()).filter(|p| before.get(*p) != after.get(*p)).collect();
        assert!(!touched.is_empty());
        for path in touched {
            assert!(planned(path), "{} is not in the plan (undo: {undo})", path.display());
        }
    }
}

#[test]
fn the_door_opens_only_for_the_setup_files() {
    let home = Home::new();
    home.put(".claude/history.jsonl", "{}\n");
    let before = home.tree();
    let refused = |edit: &dyn Fn(&mut SetupPlan)| {
        let mut plan = home.plan();
        edit(&mut plan);
        let error = format!("{:#}", apply(&home.paths, &plan).unwrap_err());
        assert!(error.contains("is not a file of frag setup"), "{error}");
        assert_eq!(home.tree(), before);
    };
    for rel in [".claude/history.jsonl", ".claude/CLAUDE.md", ".codex/auth.json", ".agents/AGENTS.md", ".bashrc", ".claude/../.bashrc"] {
        refused(&|plan| plan.changes[1].path = home.at(rel));
    }
    let target = home.at(".agents/skills/review");
    for link in [".claude/agents/review", ".codex/skills/review", ".claude/skills/../review", ".claude/skills/other"] {
        refused(&|plan| plan.links = vec![(home.at(link), target.clone(), LinkState::Create)]);
    }
    refused(&|plan| plan.links = vec![(home.at(".claude/skills/review"), home.at(".ssh"), LinkState::Create)]);
    // The guard of all other code does not know about setup.
    for change in &home.plan().changes {
        assert!(crate::fs_safe::write_file(&change.path, &crate::fs_safe::private_places(&home.paths), b"x", None).is_err(), "{:?}", change.path);
    }
}

#[test]
fn agy_gets_one_skills_entry() {
    let home = Home::new();
    let plan = home.setup();
    let entries = json!([{"path": "~/dotfiles/skills"}, {"path": "~/.agents/skills"}]);
    assert_eq!(home.json(".gemini/config/skills.json"), json!({"entries": entries}));
    home.setup();
    assert_eq!(home.json(".gemini/config/skills.json")["entries"], entries);
    assert!(plan.links.iter().all(|(link, ..)| link.starts_with(home.at(".claude/skills"))));
    assert!(!home.at(".codex/skills").exists() && !home.at(".gemini/config/skills").exists());

    // The same folder with its whole path is the same entry.
    let home = Home::new();
    let whole = json!({"entries": [{"path": home.at(".agents/skills")}]}).to_string();
    home.put(".gemini/config/skills.json", &whole);
    home.setup();
    assert_eq!(home.text(".gemini/config/skills.json"), whole);
}

#[test]
fn only_read_tools_are_approved() {
    use crate::crew::policy::{Class, Kind, Request, classify};
    let class = |name| classify(&Request { kind: Kind::Tool { server: "frag", name }, cwd: Path::new("/"), project: Path::new("/"), closed: &[] });
    assert!(READ_TOOLS.iter().all(|name| class(name) == Class::OwnTool), "the crew's policy knows them too");
    assert!(!READ_TOOLS.iter().any(|name| name.starts_with("crew_") || *name == "memory_write"));

    let home = Home::new();
    home.setup();
    let mut rules = Vec::new();
    for rel in [".claude/settings.json", ".gemini/antigravity-cli/settings.json"] {
        let all = home.json(rel);
        rules.extend(all["permissions"]["allow"].as_array().unwrap().iter().map(|r| r.as_str().unwrap().to_string()));
    }
    let frag: Vec<&String> = rules.iter().filter(|r| r.contains("frag")).collect();
    assert_eq!(frag.len(), 2 * READ_TOOLS.len());
    for rule in frag {
        let tool = rule.strip_prefix("mcp__frag__").or(rule.strip_prefix("mcp(frag/").and_then(|r| r.strip_suffix(')')));
        assert!(READ_TOOLS.contains(&tool.unwrap()), "{rule}");
    }
    assert!(!home.text(".codex/config.toml").contains("approv"));
}

#[test]
fn foreign_skill_folder_is_left_alone() {
    let home = Home::new();
    home.put(".claude/skills/review/SKILL.md", "my own\n");
    home.put(".agents/skills/other/SKILL.md", "shared\n");
    home.put(".agents/skills/linked/SKILL.md", "shared\n");
    std::os::unix::fs::symlink("/nowhere", home.at(".claude/skills/other")).unwrap();
    std::os::unix::fs::symlink("../../.agents/skills/linked", home.at(".claude/skills/linked")).unwrap();
    let plan = home.setup();
    let state = |name: &str| plan.links.iter().find(|(link, ..)| link.ends_with(name)).unwrap().2;
    assert_eq!(state("skills/review"), LinkState::Foreign);
    assert_eq!(state("skills/other"), LinkState::Foreign);
    assert_eq!(state("skills/linked"), LinkState::AlreadyOurs);
    assert_eq!(home.text(".claude/skills/review/SKILL.md"), "my own\n");
    assert_eq!(fs::read_link(home.at(".claude/skills/other")).unwrap(), Path::new("/nowhere"));
    let told: Vec<String> = show(&home.paths, &plan).into_iter().map(|(_, line)| line).collect();
    assert!(told.iter().any(|l| l.contains("~/.claude/skills/review is your own")), "{told:?}");
    // The user's own link to the shared skill is not frag's to remove.
    home.undo();
    assert!(home.at(".claude/skills/linked").is_symlink());
}

#[test]
fn instructions_that_do_not_resolve_to_agents_md_are_reported() {
    let home = Home::new();
    std::os::unix::fs::symlink("../.agents/AGENTS.md", home.at(".claude/CLAUDE.md")).unwrap();
    home.put(".codex/AGENTS.md", "# only mine\n");
    let notes = notes(&home.paths, &AgentKind::ALL);
    assert_eq!(notes.len(), 3, "{notes:?}");
    assert!(notes[0].starts_with("Codex") && notes[0].contains("~/.codex/AGENTS.md"), "{notes:?}");
    assert!(notes[1].starts_with("Agy") && notes[1].contains("ln -s ~/.agents/AGENTS.md ~/.gemini/config/AGENTS.md"), "{notes:?}");
    assert!(notes[2].starts_with("Copilot") && notes[2].contains("ln -s ~/.agents/AGENTS.md ~/.copilot/copilot-instructions.md"), "{notes:?}");
    home.setup();
    assert_eq!(home.text(".codex/AGENTS.md"), "# only mine\n");
    assert!(!home.at(".gemini/config/AGENTS.md").exists());

    // Agy reads several places; one is enough.
    for file in [".gemini/config/AGENTS.md", ".gemini/config/GEMINI.md", ".gemini/GEMINI.md"] {
        std::os::unix::fs::symlink(home.at(".agents/AGENTS.md"), home.at(file)).unwrap();
        assert_eq!(super::notes(&home.paths, &[AgentKind::Agy]), [""; 0], "{file}");
        fs::remove_file(home.at(file)).unwrap();
    }
}

#[test]
fn a_config_behind_a_link_is_written_through() {
    let home = Home::new();
    home.put("dotfiles/codex.toml", CODEX_CONFIG);
    fs::remove_file(home.at(".codex/config.toml")).unwrap();
    std::os::unix::fs::symlink("../dotfiles/codex.toml", home.at(".codex/config.toml")).unwrap();
    home.setup();
    assert_eq!(fs::read_link(home.at(".codex/config.toml")).unwrap(), Path::new("../dotfiles/codex.toml"));
    assert!(home.text("dotfiles/codex.toml").contains("[mcp_servers.frag]"));
    assert_eq!(fs::read_dir(home.at("dotfiles")).unwrap().count(), 1, "the backup stays out of the dotfiles");
    home.undo();
    assert_eq!(home.text("dotfiles/codex.toml"), CODEX_CONFIG);

    fs::remove_file(home.at("dotfiles/codex.toml")).unwrap();
    let error = format!("{:#}", plan(&home.paths, &AgentKind::ALL, false).unwrap_err());
    assert!(error.contains("config.toml is a link to a missing file"), "{error}");
}

#[test]
fn a_config_that_leads_into_a_protected_place_is_refused() {
    for (file, target, text) in [
        (".claude/settings.json", ".claude/projects/p/one.jsonl", "{\"type\":\"user\"}\n"),
        (".claude/settings.json", ".claude-work/projects/p/one.jsonl", "{\"type\":\"user\"}\n"),
        (".codex/config.toml", ".agents/AGENTS.md", "# Rules\n"),
        (".codex/config.toml", "dotfiles/rules.md", "# Rules\n"),
        (".codex/config.toml", ".config/frag/config.toml", "# mine\n"),
        (".gemini/config/skills.json", ".claude/settings.json", CLAUDE_SETTINGS),
        (".claude.json", ".ssh/hosts.json", "{}\n"),
        (".gemini/config/skills.json", ".claude.json", CLAUDE_JSON),
    ] {
        let home = Home::new();
        home.put(target, text);
        if target.starts_with("dotfiles") {
            fs::remove_file(home.at(RULES)).unwrap();
            symlink(home.at(target), home.at(RULES)).unwrap();
        }
        fs::remove_file(home.at(file)).unwrap();
        symlink(home.at(target), home.at(file)).unwrap();
        let before = home.tree();
        let error = format!("{:#}", plan(&home.paths, &AgentKind::ALL, false).unwrap_err());
        assert!(error.contains("which setup does not write") && error.contains(target), "{file} -> {target}: {error}");
        assert_eq!(home.tree(), before);
    }
}

#[test]
fn configs_shared_by_accounts_or_kept_in_dotfiles_are_written() {
    let home = Home::new();
    for (file, target) in [
        (".claude/settings.json", ".claude-work/settings.json"),
        (".claude.json", "dotfiles/.claude.json"),
        (".codex/config.toml", "dotfiles/.codex/config.toml"),
    ] {
        fs::create_dir_all(home.at(target).parent().unwrap()).unwrap();
        fs::rename(home.at(file), home.at(target)).unwrap();
        symlink(home.at(target), home.at(file)).unwrap();
    }
    // A home and a folder in one that are links themselves.
    fs::rename(home.at(".gemini"), home.at("agy")).unwrap();
    symlink("agy", home.at(".gemini")).unwrap();
    fs::rename(home.at("agy/config"), home.at("dotfiles/agy")).unwrap();
    symlink(home.at("dotfiles/agy"), home.at("agy/config")).unwrap();
    home.setup();
    assert!(home.text(".claude-work/settings.json").contains("mcp__frag__"));
    assert!(home.text("dotfiles/.codex/config.toml").contains("[mcp_servers.frag]"));
    assert!(home.text("dotfiles/agy/mcp_config.json").contains("frag"));
    assert!(home.at(".claude/settings.json").is_symlink() && home.at(".codex/config.toml").is_symlink());
}

#[test]
fn a_home_that_leads_into_a_protected_place_is_refused() {
    for (home_of, target) in [
        (".codex", ".agents/codex"), (".codex", ".ssh/codex"), (".codex", ".claude/projects/codex"), (".codex", ".claude/codex"),
        (".codex", ".config/frag/codex"), (".local/state/frag", ".agents/state"), (".local/state/frag", ".claude/state"),
    ] {
        let home = Home::new();
        fs::create_dir_all(home.at(target).parent().unwrap()).unwrap();
        fs::create_dir_all(home.at(home_of)).unwrap();
        fs::rename(home.at(home_of), home.at(target)).unwrap();
        symlink(home.at(target), home.at(home_of)).unwrap();
        let before = home.tree();
        let error = format!("{:#}", plan(&home.paths, &AgentKind::ALL, false).unwrap_err());
        assert!(error.contains("which setup does not write") && error.contains(target), "{home_of} -> {target}: {error}");
        assert_eq!(home.tree(), before);
    }
}

#[test]
fn a_link_moved_after_the_question_is_refused() {
    let home = Home::new();
    let file = home.at(".codex/config.toml");
    fs::remove_file(&file).unwrap();
    for name in ["dotfiles/one.toml", "dotfiles/two.toml"] { home.put(name, CODEX_CONFIG); }
    symlink(home.at("dotfiles/one.toml"), &file).unwrap();
    let plan = home.plan();
    fs::remove_file(&file).unwrap();
    symlink(home.at("dotfiles/two.toml"), &file).unwrap();
    let before = home.tree();
    let error = format!("{:#}", apply(&home.paths, &plan).unwrap_err());
    assert!(error.contains("changed meanwhile"), "{error}");
    assert_eq!(home.tree(), before);
}

#[test]
fn modes_are_kept_and_new_files_are_private() {
    let home = Home::new();
    fs::remove_file(home.at(".gemini/config/skills.json")).unwrap();
    let mode = |rel: &str| fs::metadata(home.at(rel)).unwrap().mode() & 0o777;
    for (rel, bits) in [(".claude.json", 0o600), (".codex/config.toml", 0o664)] {
        fs::set_permissions(home.at(rel), fs::Permissions::from_mode(bits)).unwrap();
    }
    home.setup();
    assert_eq!((mode(".claude.json"), mode(".codex/config.toml")), (0o600, 0o664));
    assert_eq!((mode(".gemini/config/skills.json"), mode(".local/state/frag/setup.json")), (0o600, 0o600));
}

#[test]
fn a_config_frag_cannot_read_stops_the_plan() {
    let home = Home::new();
    home.put(".claude/settings.json", "{ // mine\n}\n");
    let error = format!("{:#}", plan(&home.paths, &AgentKind::ALL, false).unwrap_err());
    assert!(error.contains("~/.claude/settings.json"), "{error}");
    home.put(".claude/settings.json", "{\"permissions\": []}");
    assert!(plan(&home.paths, &AgentKind::ALL, false).is_err());
}

#[test]
fn an_agent_without_a_home_is_left_out() {
    let home = Home::new();
    fs::remove_dir_all(home.at(".codex")).unwrap();
    home.setup();
    assert!(!home.at(".codex").exists());
    assert!(notes(&home.paths, &AgentKind::ALL).iter().any(|n| n == "Codex: ~/.codex does not exist; start Codex once, then run frag setup again"));
}

#[test]
fn a_second_account_keeps_its_own_registration() {
    let home = Home::new();
    fs::create_dir_all(home.at(".claude-work")).unwrap();
    home.setup();
    let work = home.paths.clone().with_agent_root(AgentKind::Claude, home.at(".claude-work"));
    assert!(!registered(&work, AgentKind::Claude));
    apply(&work, &plan(&work, &[AgentKind::Claude], false).unwrap()).unwrap();
    assert!(registered(&work, AgentKind::Claude) && home.at(".claude-work/.claude.json").exists());
    // Undo in one account leaves the other one, and the record still knows it.
    let undone = home.undo();
    assert!(!registered(&home.paths, AgentKind::Claude) && registered(&work, AgentKind::Claude));
    let shown = show(&home.paths, &undone);
    assert!(shown.contains(&(Mark::Note, "~/.claude-work/.claude.json belongs to an agent home that is not active and stays".into())), "{shown:?}");
    apply(&work, &plan(&work, &AgentKind::ALL, true).unwrap()).unwrap();
    assert!(fs::read_dir(home.at(".claude-work")).unwrap().flatten().all(|e| e.file_name().to_string_lossy().contains(".bak.")));
    assert!(!home.paths.state_dir.join("setup.json").exists());
}

#[test]
fn registered_needs_a_server_that_runs_frag() {
    let home = Home::new();
    let codex = |text: &str| {
        home.put(".codex/config.toml", text);
        registered(&home.paths, AgentKind::Codex)
    };
    assert!(!codex(""));
    assert!(codex("[mcp_servers.frag]\ncommand = \"frag\"\nargs = [\"mcp\"]\n"));
    assert!(home.plan().changes.iter().all(|c| !c.after.contains(&exe()) || !c.path.ends_with("config.toml")), "the user's own entry is good");
    assert!(!codex("[mcp_servers.frag]\ncommand = \"frag\"\nargs = [\"mcp\"]\nenabled = false\n"));
    assert!(!codex("[mcp_servers.frag]\ncommand = \"/gone/frag\"\nargs = [\"mcp\"]\n"));
    assert!(!codex("[mcp_servers.frag]\ncommand = \"frag\"\nargs = [\"mcp\", \"--session\", \"x\"]\n"));
    assert!(!codex("not toml"));
}

#[test]
fn the_diff_shows_changed_lines_and_no_neighbours() {
    let home = Home::new();
    home.put(".gemini/config/mcp_config.json", r#"{"mcpServers":{"x":{"command":"x","env":{"KEY":"neighbour-secret"}}}}"#);
    let plan = home.plan();
    let shown = show(&home.paths, &plan);
    let text: Vec<String> = shown.iter().map(|(mark, line)| format!("{mark:?} {line}")).collect();
    let text = text.join("\n");
    assert!(!text.contains("neighbour-secret"), "{text}");
    for line in [
        "File ~/.claude.json",
        "Add     \"frag\": {",
        "Add permissions.allow: \"mcp__frag__history_show\"",
        "Add memories = false",
        "Add [mcp_servers.frag]",
    ] {
        assert!(text.contains(line), "{line:?} in {text}");
    }
    assert!(!text.contains("Remove"), "{text}");
    assert!(text.contains("Add ~/.claude/skills/review -> ~/.agents/skills/review"), "{text}");
    // Control characters of a config cannot drive the terminal.
    home.put(".codex/config.toml", "mcp_servers.frag = { command = \"/old/frag\", args = [\"\u{9b}31m\"] }\n");
    assert!(show(&home.paths, &home.plan()).iter().all(|(_, line)| !line.contains('\u{9b}')));
}

#[test]
fn doctor_says_what_is_set_up() {
    let home = Home::new();
    home.put(".claude/skills/review/SKILL.md", "my own\n");
    let text = report(&home.paths, &AgentKind::ALL).join("\n");
    assert!(text.starts_with("setup: not in Claude, Codex, Agy, Copilot\n  run frag setup"), "{text}");
    home.setup();
    let text = report(&home.paths, &AgentKind::ALL).join("\n");
    assert!(text.starts_with("setup: in Claude, Codex, Agy, Copilot\n"), "{text}");
    assert!(!text.contains("run frag setup") && text.contains("~/.claude/skills/review is your own"), "{text}");
    home.put(".codex/config.toml", "a = 1\nTOKEN = neighbour-secret\n");
    let text = report(&home.paths, &AgentKind::ALL).join("\n");
    assert!(text.starts_with("setup: in Claude, Agy, Copilot · not in Codex\n  frag cannot edit ~/.codex/config.toml: "), "{text}");
    assert!(text.contains("at line 2") && !text.contains("neighbour-secret"), "{text}");
}

#[test]
fn finding_3_show_never_leaks_neighbours_or_unowned_replaced_values() {
    let home = Home::new();
    // 1) Large TOML (>2,500 lines) with neighbour secret.
    let mut big = String::from("[features]\nmemories = true\n");
    for i in 0..2_600 {
        big.push_str(&format!("# line {i} NEIGHBOUR_BIG_SECRET\n"));
    }
    home.put(".codex/config.toml", &big);
    // 2) One-line JSON with secret between two edits.
    home.put(".claude/settings.json",
        r#"{"permissions":{"allow":["WebSearch"]},"env":{"API_KEY":"ONE_LINE_SECRET"},"autoMemoryDirectory":"~/private-dir"}"#);
    // 3) Multiline JSON with trailing whitespace / shared closing brace.
    home.put(".claude.json",
        "{\n  \"mcpServers\": {\n    \"gh\": {\"token\": \"BRACE_SECRET\"} } ,\n  \"userID\": \"1\"\n}\n");
    home.put(".gemini/config/mcp_config.json",
        r#"{"mcpServers":{"frag":{"command":"/old/frag","args":["mcp","--session","x"]}}}"#);
    let shown: Vec<String> = show(&home.paths, &home.plan()).into_iter().map(|(m, l)| format!("{m:?} {l}")).collect();
    let text = shown.join("\n");
    for secret in ["NEIGHBOUR_BIG_SECRET", "ONE_LINE_SECRET", "BRACE_SECRET", "~/private-dir"] {
        assert!(!text.contains(secret), "leaked {secret} in:\n{text}");
    }
    // Frag's own key replaced value IS shown.
    assert!(text.contains("/old/frag"), "{text}");
    // 4) Inline TOML table <= 160 chars with neighbour secret.
    home.put(".codex/config.toml", "features = { secret = \"INLINE_SECRET\", memories = true }\n");
    let inline_text: Vec<String> = show(&home.paths, &home.plan()).into_iter().map(|(_, l)| l).collect();
    let inline_text = inline_text.join("\n");
    assert!(!inline_text.contains("INLINE_SECRET"), "{inline_text}");
}

#[test]
fn finding_5_disabled_true_and_other_frag_binary() {
    let home = Home::new();
    // Agy "disabled": true counts as not registered and setup fixes it.
    home.put(".gemini/config/mcp_config.json", r#"{"mcpServers":{"frag":{"command":"frag","args":["mcp"],"disabled":true}}}"#);
    assert!(!registered(&home.paths, AgentKind::Agy));
    let p = home.plan();
    assert!(p.changes.iter().any(|c| c.path.ends_with("mcp_config.json")));

    // A directory named `frag` does not count as registered.
    let dir_frag = home.at("fake-dir/frag");
    fs::create_dir_all(&dir_frag).unwrap();
    home.put(".codex/config.toml", &format!("[mcp_servers.frag]\ncommand = {:?}\nargs = [\"mcp\"]\n", dir_frag.to_str().unwrap()));
    assert!(!registered(&home.paths, AgentKind::Codex));

    // Another existing frag file counts as registered, and doctor & setup say it is another one.
    let other_frag = home.at("other/bin/frag");
    home.put("other/bin/frag", "#!/bin/sh\n");
    home.put(".codex/config.toml", &format!("[mcp_servers.frag]\ncommand = {:?}\nargs = [\"mcp\"]\n", other_frag.to_str().unwrap()));
    assert!(registered(&home.paths, AgentKind::Codex));
    let doc = report(&home.paths, &[AgentKind::Codex]).join("\n");
    assert!(doc.contains("in Codex") && doc.contains("another"), "{doc}");
    let setup_notes = notes(&home.paths, &[AgentKind::Codex]).join("\n");
    assert!(setup_notes.contains("another"), "{setup_notes}");
}

#[test]
fn finding_8_non_dir_or_unreadable_skills_fails_in_plan() {
    let home = Home::new();
    home.put(".claude/skills", "not a dir\n");
    assert!(plan(&home.paths, &AgentKind::ALL, false).is_err());

    fs::remove_file(home.at(".claude/skills")).unwrap();
    fs::create_dir_all(home.at(".claude/skills")).unwrap();
    fs::set_permissions(home.at(".claude/skills"), fs::Permissions::from_mode(0o000)).unwrap();
    let res = plan(&home.paths, &AgentKind::ALL, false);
    fs::set_permissions(home.at(".claude/skills"), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(res.is_err());
}

#[test]
fn finding_11_readonly_config_is_refused() {
    let home = Home::new();
    let codex = home.at(".codex/config.toml");
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o444)).unwrap();
    let err = format!("{:#}", plan(&home.paths, &AgentKind::ALL, false).unwrap_err());
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(err.contains("read-only"), "{err}");

    // Becoming read-only between plan and apply stops before writing any file.
    let planned = home.plan();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o444)).unwrap();
    let before = home.tree();
    let res = apply(&home.paths, &planned);
    assert!(res.is_err());
    assert_eq!(home.tree(), before);
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn finding_13_undo_prunes_deleted_home_and_reports_inactive_links() {
    let home = Home::new();
    home.setup();
    fs::remove_dir_all(home.at(".codex")).unwrap();
    let undone = home.undo();
    assert!(!home.paths.state_dir.join("setup.json").exists(), "stale deleted-home entry must be pruned");
    let shown = show(&home.paths, &undone).into_iter().map(|(_, l)| l).collect::<Vec<_>>().join("\n");
    assert!(!shown.contains(".codex/config.toml"), "{shown}");

    // Account 1 only has a skill link recorded (configs already set up).
    let home2 = Home::new();
    home2.setup();
    // Simulate Account 1 having only a skill link recorded in setup.json.
    let work = home2.paths.clone().with_agent_root(AgentKind::Claude, home2.at(".claude-work"));
    fs::create_dir_all(home2.at(".claude-work")).unwrap();
    // Undo only configs of home2 by keeping only the skill link in setup.json:
    let rec = serde_json::json!({
        "files": {},
        "links": { home2.at(".claude/skills/review").to_string_lossy().to_string(): home2.at(".agents/skills/review") },
        "dirs": []
    });
    fs::write(home2.paths.state_dir.join("setup.json"), serde_json::to_string_pretty(&rec).unwrap()).unwrap();
    let work_undo = plan(&work, &AgentKind::ALL, true).unwrap();
    let shown2 = show(&work, &work_undo).into_iter().map(|(_, l)| l).collect::<Vec<_>>().join("\n");
    assert!(shown2.contains(".claude/skills/review belongs to an agent home that is not active and stays"), "{shown2}");
}
