use super::agy::AgyAdapter;
use super::claude::ClaudeAdapter;
use super::codex::CodexAdapter;
use super::{Grant, HeadlessRequest, Injection};
use crate::config::AgentCfg;
use crate::crew::model::{Approvals, Role};
use crate::settings::McpServer;
use std::path::PathBuf;
use std::process::Command;

const TOKEN: &str = "tok-secret-123";

/// One shared instructions file: a directory per request filled the temp dir over many runs.
fn instructions() -> PathBuf {
    static FILE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    FILE.get_or_init(|| {
        let dir = std::env::temp_dir().join("frag-headless-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("instructions.md");
        // Staged and renamed, so a parallel test run never reads a partial file.
        let staged = dir.join(format!("instructions.{}.tmp", std::process::id()));
        std::fs::write(&staged, "SHARED").unwrap();
        std::fs::rename(&staged, &file).unwrap();
        file
    }).clone()
}

fn req(role: Role, approvals: Approvals) -> HeadlessRequest {
    let instructions = instructions();
    let shared = McpServer { command: Some("shared-mcp".into()), args: vec!["serve".into()], env: [("API_TOKEN".to_string(), TOKEN.to_string())].into(), ..Default::default() };
    HeadlessRequest {
        driver_id: "driver1".into(), resume: None,
        frag_paths: crate::config::Paths::with_home(std::path::Path::new("/frag-home")),
        cwd: "/work/proj".into(), model: "m1".into(), effort: "low".into(), crew: "crew1".into(), role,
        frag_session: "role-sid".into(), role_prompt: "ROLE".into(), access: role.access(), approvals,
        injection: Injection {
            instructions_file: Some(instructions), instructions_text: Some("SHARED".into()),
            plugin_dirs: vec!["/plug".into()], frag_bin: Some("/bin/frag".into()),
            mcp: vec![("shared".into(), shared)], ..Default::default()
        },
    }
}

/// A Claude request with the private files a caller must supply.
fn claude_req(role: Role, approvals: Approvals) -> HeadlessRequest {
    let mut r = req(role, approvals);
    r.injection.settings_file = Some("/gen/claude/settings-1.json".into());
    r.injection.mcp_config_file = Some("/gen/claude/mcp-1.json".into());
    r.injection.system_prompt_file = Some("/gen/claude/prompt-1.md".into());
    r
}

/// No secret and no instruction text in argv.
fn argv_clean(args: &[String]) {
    for a in args {
        for bad in [TOKEN, "SHARED", "ROLE", "FRAG_CREW"] {
            assert!(!a.contains(bad), "{bad} in argv: {a}");
        }
    }
}

fn args(c: &Command) -> Vec<String> {
    c.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
}

fn env(c: &Command, key: &str) -> Option<String> {
    c.get_envs().find(|(k, _)| *k == key).and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
}

fn value<'a>(args: &'a [String], flag: &str) -> &'a str {
    let at = args.iter().position(|a| a == flag).unwrap_or_else(|| panic!("missing {flag}"));
    &args[at + 1]
}

fn crew_env_ok(c: &Command, agent: &str) {
    assert_eq!(env(c, "FRAG_CREW").as_deref(), Some("crew1"));
    assert!(env(c, "FRAG_ROLE").is_some());
    assert_eq!(env(c, "FRAG_SESSION_ID").as_deref(), Some("role-sid"));
    assert_eq!(env(c, "FRAG_CWD").as_deref(), Some("/work/proj"));
    assert_eq!(env(c, "FRAG_AGENT").as_deref(), Some(agent));
    assert!(c.get_envs().any(|(k, v)| k == "FRAG_WORKSPACE" && v.is_none()));
    assert_eq!(c.get_current_dir().unwrap(), std::path::Path::new("/work/proj"));
}

fn no_resume(args: &[String]) {
    for a in args {
        for bad in ["resume", "--session-id", "--conversation", "--continue", "--fork"] {
            assert!(!a.contains(bad), "unexpected {bad} in {a}");
        }
    }
}

#[test]
fn grants_follow_access_and_approvals() {
    for approvals in [Approvals::Auto, Approvals::Ask, Approvals::Bypass] {
        for role in [Role::Coordinator, Role::Planner, Role::Reviewer] {
            assert_eq!(req(role, approvals).grant(), Grant::ReadOnly);
        }
    }
    assert_eq!(req(Role::Executor, Approvals::Auto).grant(), Grant::Write { ask: false });
    assert_eq!(req(Role::Tester, Approvals::Ask).grant(), Grant::Write { ask: true });
    assert_eq!(req(Role::Executor, Approvals::Bypass).grant(), Grant::Bypass);
}

#[test]
fn claude_headless_arguments_and_env() {
    let adapter = ClaudeAdapter::new(PathBuf::from("/home/claude"));
    let cfg = AgentCfg::default();
    let r = claude_req(Role::Executor, Approvals::Auto);
    let c = adapter.headless_command(&r, &cfg).unwrap();
    let a = args(&c);
    argv_clean(&a);
    assert_eq!(&a[..6], ["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"]);
    assert_eq!(value(&a, "--model"), "m1");
    assert_eq!(value(&a, "--effort"), "low");
    assert!(a.contains(&"--strict-mcp-config".to_string()));
    assert_eq!(value(&a, "--append-system-prompt-file"), "/gen/claude/prompt-1.md");
    assert!(!a.iter().any(|x| x == "--append-system-prompt"));
    assert_eq!(super::claude::headless_system_prompt(&r).unwrap(), "SHARED\n\nROLE");
    assert_eq!(value(&a, "--plugin-dir"), "/plug");
    assert_eq!(value(&a, "--permission-mode"), "auto");
    assert!(a.contains(&"--allow-dangerously-skip-permissions".to_string()));
    assert!(!a.contains(&"--permission-prompt-tool".to_string()));
    assert!(!a.contains(&"--tools".to_string()));
    no_resume(&a);
    assert_eq!(value(&a, "--mcp-config"), "/gen/claude/mcp-1.json");
    let mcp: serde_json::Value = serde_json::from_str(&super::claude::headless_mcp_json(&r).unwrap()).unwrap();
    assert_eq!(mcp["mcpServers"]["shared"]["env"]["API_TOKEN"], TOKEN);
    assert_eq!(mcp["mcpServers"]["shared"]["command"], "shared-mcp");
    assert_eq!(mcp["mcpServers"]["frag"]["command"], "/bin/frag");
    assert_eq!(mcp["mcpServers"]["frag"]["args"], serde_json::json!(["mcp", "--session", "role-sid"]));
    let e = &mcp["mcpServers"]["frag"]["env"];
    assert_eq!(e["FRAG_CREW"], "crew1");
    assert_eq!(e["FRAG_ROLE"], "executor");
    assert_eq!(e["FRAG_SESSION_ID"], "role-sid");
    assert_eq!(e["FRAG_CWD"], "/work/proj");
    assert_eq!(e["FRAG_AGENT"], "claude");
    assert_eq!(env(&c, "CLAUDE_CONFIG_DIR").as_deref(), Some("/home/claude"));
    assert_eq!(env(&c, "FRAG_ROLE").as_deref(), Some("executor"));
    crew_env_ok(&c, "claude");
}

#[test]
fn claude_needs_private_mcp_and_prompt_files() {
    let adapter = ClaudeAdapter::new(PathBuf::from("/home/claude"));
    let mut r = claude_req(Role::Executor, Approvals::Auto);
    r.injection.mcp_config_file = None;
    assert!(adapter.headless_command(&r, &AgentCfg::default()).is_err());
    let mut r = claude_req(Role::Executor, Approvals::Auto);
    r.injection.settings_file = None;
    assert!(adapter.headless_command(&r, &AgentCfg::default()).is_err());
    let mut r = claude_req(Role::Executor, Approvals::Auto);
    r.injection.system_prompt_file = None;
    assert!(adapter.headless_command(&r, &AgentCfg::default()).is_err());
}

#[test]
fn claude_permission_modes() {
    let adapter = ClaudeAdapter::new(PathBuf::from("/home/claude"));
    let cfg = AgentCfg::default();
    let a = |role, approvals| args(&adapter.headless_command(&claude_req(role, approvals), &cfg).unwrap());
    let ask = a(Role::Executor, Approvals::Ask);
    assert_eq!(value(&ask, "--permission-mode"), "manual");
    assert_eq!(value(&ask, "--permission-prompt-tool"), "stdio");
    assert_eq!(value(&ask, "--permission-prompts"), "host");
    let tester = a(Role::Tester, Approvals::Bypass);
    assert_eq!(value(&tester, "--permission-mode"), "bypassPermissions");
    for approvals in [Approvals::Auto, Approvals::Ask, Approvals::Bypass] {
        for role in [Role::Planner, Role::Reviewer, Role::Coordinator] {
            let ro = a(role, approvals);
            assert_eq!(value(&ro, "--permission-mode"), "manual");
            assert_eq!(value(&ro, "--tools"), if role == Role::Coordinator { "" } else { "Read,Glob,Grep,Skill" });
            assert!(!ro.contains(&"--allow-dangerously-skip-permissions".to_string()));
            assert!(!ro.iter().any(|x| x.contains("bypass")));
        }
    }
    let coordinator = a(Role::Coordinator, Approvals::Auto);
    assert_eq!(value(&coordinator, "--tools"), "");
}

#[test]
fn claude_rejects_bad_model_and_missing_frag() {
    let adapter = ClaudeAdapter::new(PathBuf::from("/home/claude"));
    let mut r = claude_req(Role::Executor, Approvals::Auto);
    r.model = "--evil".into();
    assert!(adapter.headless_command(&r, &AgentCfg::default()).is_err());
    let mut r = claude_req(Role::Executor, Approvals::Auto);
    r.injection.frag_bin = None;
    assert!(adapter.headless_command(&r, &AgentCfg::default()).is_err());
}

#[test]
fn claude_resume_uses_the_same_permissions_tools_and_instructions() {
    let adapter = ClaudeAdapter::new(PathBuf::from("/home/claude"));
    let cfg = AgentCfg::default();
    let mut request = claude_req(Role::Executor, Approvals::Ask);
    let fresh = args(&adapter.headless_command(&request, &cfg).unwrap());
    request.resume = Some("resume-id".into());
    let mut resumed = args(&adapter.headless_command(&request, &cfg).unwrap());
    let at = resumed.iter().position(|arg| arg == "--resume").unwrap();
    assert_eq!(resumed.drain(at..at + 2).collect::<Vec<_>>(), ["--resume", "resume-id"]);
    assert_eq!(fresh, resumed);
}

#[test]
fn codex_headless_command_and_thread_start() {
    let adapter = CodexAdapter::new(PathBuf::from("/home/codex"));
    let cfg = AgentCfg::default();
    let (c, start) = adapter.headless_command(&req(Role::Executor, Approvals::Auto), &cfg).unwrap();
    assert_eq!(args(&c), ["app-server"]);
    argv_clean(&args(&c));
    assert_eq!(env(&c, "CODEX_HOME").as_deref(), Some("/home/codex"));
    assert_eq!(env(&c, "FRAG_ROLE").as_deref(), Some("executor"));
    crew_env_ok(&c, "codex");
    assert_eq!((start.sandbox, start.approval_policy), ("workspace-write", "never"));
    assert_eq!(start.developer_instructions, "SHARED\n\nROLE");
    let params = start.thread_start_params();
    assert_eq!(params["model"], "m1");
    assert_eq!(params["cwd"], "/work/proj");
    assert_eq!(params["config"]["model_reasoning_effort"], "low");
    let frag = &params["config"]["mcp_servers"]["frag"];
    assert_eq!(frag["command"], "/bin/frag");
    assert_eq!(frag["args"], serde_json::json!(["mcp", "--session", "role-sid"]));
    assert_eq!(frag["env"]["FRAG_CREW"], "crew1");
    assert_eq!(frag["env"]["FRAG_AGENT"], "codex");
    assert_eq!(frag["default_tools_approval_mode"], "approve");
    let shared = &params["config"]["mcp_servers"]["shared"];
    assert_eq!(shared["command"], "shared-mcp");
    // Auto and bypass write roles use shared servers without asking; ask and read-only roles
    // keep Codex's own default.
    assert_eq!(shared["default_tools_approval_mode"], "approve");
    let shared_mode = |role, approvals| {
        let start = adapter.headless_command(&req(role, approvals), &cfg).unwrap().1;
        start.thread_start_params()["config"]["mcp_servers"]["shared"].get("default_tools_approval_mode").cloned()
    };
    assert_eq!(shared_mode(Role::Executor, Approvals::Bypass), Some("approve".into()));
    assert_eq!(shared_mode(Role::Executor, Approvals::Ask), None);
    assert_eq!(shared_mode(Role::Reviewer, Approvals::Auto), None);
    let coordinator = adapter.headless_command(&req(Role::Coordinator, Approvals::Ask), &cfg).unwrap().1;
    assert_eq!((coordinator.sandbox, coordinator.approval_policy), ("read-only", "never"));
    assert_eq!(coordinator.thread_start_params()["config"]["mcp_servers"]["frag"]["default_tools_approval_mode"],
        "approve");
    assert!(params["config"]["features"].get("multi_agent").is_none());
    // No subagents allowed: Codex starts without its agent tools.
    let mut none = req(Role::Executor, Approvals::Auto);
    none.injection.denied_subagents = vec!["*".into()];
    let (_, start) = adapter.headless_command(&none, &cfg).unwrap();
    let features = &start.config["features"];
    assert_eq!(features["multi_agent"], false);
    assert_eq!(features["multi_agent_v2"], false);
    assert_eq!(features["hooks"], false);
    assert!(features.get("skip_host_skill_discovery").is_none());
    assert!(params.get("threadId").is_none());
    no_resume(&args(&c));
}

#[test]
fn codex_sandbox_and_approval_by_role_and_mode() {
    let adapter = CodexAdapter::new(PathBuf::from("/home/codex"));
    let cfg = AgentCfg::default();
    let s = |role, approvals| adapter.headless_command(&req(role, approvals), &cfg).unwrap().1;
    for approvals in [Approvals::Auto, Approvals::Ask, Approvals::Bypass] {
        for role in [Role::Planner, Role::Reviewer, Role::Coordinator] {
            let start = s(role, approvals);
            assert_eq!((start.sandbox, start.approval_policy), ("read-only", "never"));
        }
    }
    let ask = s(Role::Executor, Approvals::Ask);
    assert_eq!((ask.sandbox, ask.approval_policy), ("workspace-write", "untrusted"));
    let bypass = s(Role::Tester, Approvals::Bypass);
    assert_eq!((bypass.sandbox, bypass.approval_policy), ("danger-full-access", "never"));
}

#[test]
fn agy_headless_command_and_acp_setup() {
    let root = PathBuf::from("/home/agy/.gemini");
    let adapter = AgyAdapter::new(root);
    let cfg = AgentCfg::default();
    let (c, setup) = adapter.headless_command(&req(Role::Reviewer, Approvals::Bypass), &cfg).unwrap();
    assert_eq!(args(&c), ["acp", "--disable-telemetry"]);
    argv_clean(&args(&c));
    assert_eq!(env(&c, "HOME").as_deref(), Some("/home/agy"));
    assert_eq!(env(&c, "FRAG_ROLE").as_deref(), Some("reviewer"));
    crew_env_ok(&c, "agy");
    assert!(setup.preamble.starts_with("SHARED\n\n"));
    assert!(setup.preamble.ends_with("\n\nROLE"));
    assert!(setup.preamble.contains("HOME=/frag-home"));
    assert_eq!(setup.options.last().unwrap(), &("mode", "plan".to_string()));
    assert_eq!(setup.options[0], ("model", "m1".to_string()));
    assert!(setup.options.contains(&("thought_level", "low".to_string())));
    let servers = setup.mcp_servers.as_array().unwrap();
    assert_eq!(servers[0]["name"], "shared");
    let frag = servers.last().unwrap();
    assert_eq!(frag["name"], "frag");
    let env = frag["env"].as_array().unwrap();
    assert!(env.iter().any(|e| e["name"] == "FRAG_CREW" && e["value"] == "crew1"));
    assert!(env.iter().any(|e| e["name"] == "FRAG_CREW_DRIVER" && e["value"] == "driver1"));
    assert!(env.iter().any(|e| e["name"] == "HOME" && e["value"] == "/frag-home"));
    assert!(env.iter().any(|e| e["name"] == "XDG_DATA_HOME" && e["value"] == "/frag-home/.local/share"));
}

#[test]
fn agy_modes_and_bypass_flag() {
    let adapter = AgyAdapter::new(PathBuf::from("/home/agy/.gemini"));
    let cfg = AgentCfg::default();
    let go = |role, approvals| adapter.headless_command(&req(role, approvals), &cfg).unwrap();
    let mode = |setup: &super::agy::AcpSetup| setup.options.iter().find(|(k, _)| *k == "mode").unwrap().1.clone();
    let (c, setup) = go(Role::Executor, Approvals::Bypass);
    assert!(args(&c).contains(&"--dangerously-skip-permissions".to_string()));
    assert_eq!(mode(&setup), "auto");
    let (c, setup) = go(Role::Executor, Approvals::Auto);
    assert!(!args(&c).contains(&"--dangerously-skip-permissions".to_string()));
    assert_eq!(mode(&setup), "auto");
    assert_eq!(mode(&go(Role::Tester, Approvals::Ask).1), "default");
    for approvals in [Approvals::Auto, Approvals::Ask, Approvals::Bypass] {
        for role in [Role::Planner, Role::Reviewer, Role::Coordinator] {
            let (c, setup) = go(role, approvals);
            assert!(!args(&c).iter().any(|a| a.contains("dangerously")));
            assert_eq!(mode(&setup), "plan");
        }
    }
}

#[test]
fn claude_role_args_deny_subagents() {
    let mut r = claude_req(Role::Executor, Approvals::Auto);
    r.injection.denied_subagents = vec!["lint".into(), "Explore".into()];
    let cmd = crate::adapters::claude::ClaudeAdapter::new("/claude-home".into())
        .headless_command(&r, &crate::config::Config::default().agents.claude).unwrap();
    let a = args(&cmd);
    assert_eq!(value(&a, "--disallowedTools"), "Task(lint),Agent(lint),Task(Explore),Agent(Explore)");
    r.injection.denied_subagents = vec!["*".into()];
    let cmd = crate::adapters::claude::ClaudeAdapter::new("/claude-home".into())
        .headless_command(&r, &crate::config::Config::default().agents.claude).unwrap();
    assert_eq!(value(&args(&cmd), "--disallowedTools"), "Task,Agent");
    r.injection.denied_subagents.clear();
    let cmd = crate::adapters::claude::ClaudeAdapter::new("/claude-home".into())
        .headless_command(&r, &crate::config::Config::default().agents.claude).unwrap();
    assert!(!args(&cmd).iter().any(|x| x == "--disallowedTools"));
}

#[test]
fn validate_rejects_bad_resume_id_and_accepts_normal_id() {
    let mut r = req(Role::Executor, Approvals::Auto);
    r.resume = Some("--dangerously-skip-permissions".into());
    assert!(r.validate().is_err());
    r.resume = Some(String::new());
    assert!(r.validate().is_err());
    r.resume = Some("bad id".into());
    assert!(r.validate().is_err());
    r.resume = Some("bad\nid".into());
    assert!(r.validate().is_err());
    r.resume = Some("550e8400-e29b-41d4-a716-446655440000".into());
    assert!(r.validate().is_ok());
}

#[test]
fn interactive_features_and_skills_follow_role_access() -> anyhow::Result<()> {
    let cfg = AgentCfg::default();
    for role in Role::ALL {
        let coordinator = role == Role::Coordinator;
        let r = claude_req(role, Approvals::Ask);
        let claude = args(&ClaudeAdapter::new("/claude".into()).headless_command(&r, &cfg)?);
        assert_eq!(value(&claude, "--setting-sources"), "");
        assert_eq!(value(&claude, "--settings"), "/gen/claude/settings-1.json");
        assert!(!claude.iter().any(|a| a == "--bare" || a == "--safe-mode"));
        assert_eq!(claude.iter().any(|a| a == "--disable-slash-commands"), coordinator);
        assert_eq!(claude.iter().any(|a| a == "--plugin-dir"), !coordinator);
        assert_eq!(value(&claude, "--allowedTools"), "mcp__frag");
        assert_eq!(value(&claude, "--permission-prompts"), "host");

        let (_, start) = CodexAdapter::new("/codex".into()).headless_command(&r, &cfg)?;
        let features = &start.thread_start_params()["config"]["features"];
        for key in ["hooks", "apps", "tui_workspace", "plugins"] {
            assert_eq!(features[key], false, "{role} {key}");
        }
        if coordinator {
            assert_eq!(features["skip_host_skill_discovery"], true);
            assert_eq!(features["multi_agent"], false);
            assert_eq!(features["multi_agent_v2"], false);
        } else {
            for key in ["skip_host_skill_discovery", "multi_agent", "multi_agent_v2"] {
                assert!(features.get(key).is_none());
            }
        }

        let (agy, setup) = AgyAdapter::new("/agy/.gemini".into()).headless_command(&r, &cfg)?;
        assert_eq!(args(&agy).iter().any(|a| a == "--include-default-customizations=false"), coordinator);
        assert_eq!(setup.mcp_servers[1]["name"], "frag");
    }
    Ok(())
}

#[test]
fn agy_role_inherits_or_discovers_rust_homes() -> anyhow::Result<()> {
    // Change the environment only in a child test process, never under parallel tests.
    const CHILD: &str = "FRAG_TEST_AGY_RUST_HOMES";
    if std::env::var_os(CHILD).is_none() {
        for inherited in [None, Some("CARGO_HOME"), Some("RUSTUP_HOME")] {
            let mut child = Command::new(std::env::current_exe()?);
            child.args(["--exact", "adapters::headless_tests::agy_role_inherits_or_discovers_rust_homes"])
                .env(CHILD, "1").env_remove("CARGO_HOME").env_remove("RUSTUP_HOME");
            if let Some(key) = inherited { child.env(key, "/custom"); }
            let out = child.output()?;
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        }
        return Ok(());
    }

    let dir = tempfile::tempdir()?;
    let mut r = req(Role::Executor, Approvals::Auto);
    r.frag_paths = crate::config::Paths::with_home(dir.path());
    let adapter = AgyAdapter::new(r.frag_paths.agy_root());
    let command = || adapter.headless_command(&r, &AgentCfg::default()).map(|pair| pair.0);
    let absent = command()?;
    for (key, folder) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        assert!(!absent.get_envs().any(|(k, _)| k == key));
        let path = dir.path().join(folder);
        std::fs::create_dir(&path)?;
        let cmd = command()?;
        if std::env::var_os(key).is_some() {
            assert!(!cmd.get_envs().any(|(k, _)| k == key), "inherit {key} unchanged");
        } else {
            assert_eq!(env(&cmd, key).as_deref(), path.to_str());
        }
        assert_eq!(env(&cmd, "HOME").as_deref(), r.frag_paths.agy_home().to_str());
    }
    Ok(())
}

#[test]
fn agy_preamble_documents_real_home_and_keeps_isolated_process_home() {
    let adapter = AgyAdapter::new(PathBuf::from("/isolated/agy/.gemini"));
    let cfg = AgentCfg::default();
    let (cmd, setup) = adapter.headless_command(&req(Role::Executor, Approvals::Auto), &cfg).unwrap();
    // Isolated Agy process HOME is unchanged.
    assert_eq!(env(&cmd, "HOME").as_deref(), Some("/isolated/agy"));
    // Preamble informs the role of the user's real HOME and XDG_CONFIG_HOME.
    assert!(setup.preamble.contains("/frag-home"), "{}", setup.preamble);
    assert!(setup.preamble.contains("/frag-home/.config"), "{}", setup.preamble);
    assert!(setup.preamble.contains("HOME=/frag-home"), "{}", setup.preamble);
    assert!(setup.preamble.contains("XDG_CONFIG_HOME=/frag-home/.config"), "{}", setup.preamble);
}
