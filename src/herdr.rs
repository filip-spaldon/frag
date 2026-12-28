//! herdr (SPEC §16.6). Inside it frag hosts nothing: the agent runs in a tab of the workspace frag
//! is in, and herdr says what it does. frag only adds tabs and switches to them.

use crate::host::RunState;
use crate::model::AgentKind;
use crate::open::OpenPlan;
use crate::query_child::QueryChild;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// What frag's crew windows are called in herdr.
const CREW: &str = "crew";
/// And those of Solo.
const SOLO: &str = "solo";
/// The token of a pane that names the crew it shows. herdr lists it with the pane; the session of an agent it does not
/// know it leaves out.
const TOKEN: &str = "frag";
/// How long herdr has to answer.
const ASK: Duration = Duration::from_secs(5);
/// `agent start` returns once the agent is ready; herdr itself gives it 30 s.
const START: Duration = Duration::from_secs(40);

#[derive(Clone, Debug)]
pub struct Herdr {
    bin: PathBuf,
    workspace: String,
    /// The pane this frag runs in.
    pane: Option<String>,
    /// Its tab.
    tab: Option<String>,
    ask: Duration,
    start: Duration,
}

/// An agent in a pane of herdr.
#[derive(Clone, Debug, PartialEq)]
pub struct PaneAgent {
    pub pane: String,
    pub tab: String,
    /// The name it was started with; empty for one nobody named.
    pub name: String,
    pub agent: Option<AgentKind>,
    pub cwd: PathBuf,
    pub native_id: Option<String>,
    /// The session of the crew a window of frag shows there.
    pub crew: Option<String>,
    /// `None` when herdr cannot tell.
    pub state: Option<RunState>,
}

/// What came of a start.
#[derive(Debug)]
pub enum Started {
    Tab(PaneAgent),
    /// herdr certainly started no agent, for this reason, and its tab is closed.
    Nothing(String),
    /// No agent came up as far as herdr says, but the tab could not be closed.
    Stuck(PaneAgent, String),
}

/// A call that failed, with herdr's error code when it gave one.
struct Failure {
    code: String,
    why: String,
    /// herdr gave no answer in time.
    silent: bool,
}

impl Herdr {
    /// The herdr this frag runs in.
    pub fn current() -> Option<Self> {
        Self::from_env(|name| std::env::var(name).ok(), "herdr".into())
    }

    fn from_env(var: impl Fn(&str) -> Option<String>, bin: PathBuf) -> Option<Self> {
        if var("HERDR_ENV").as_deref() != Some("1") {
            return None;
        }
        let workspace = var("HERDR_WORKSPACE_ID").filter(|w| !w.is_empty())?;
        let pane = var("HERDR_PANE_ID").filter(|p| !p.is_empty());
        let tab = var("HERDR_TAB_ID").filter(|t| !t.is_empty());
        Some(Herdr { bin, workspace, pane, tab, ask: ASK, start: START })
    }

    #[cfg(test)]
    pub(crate) fn limits(mut self, ask: Duration, start: Duration) -> Self {
        (self.ask, self.start) = (ask, start);
        self
    }

    fn call(&self, args: &[&OsStr], limit: Duration) -> Result<Value, Failure> {
        let failed = |why: String| Failure { code: String::new(), why, silent: false };
        let output = QueryChild::output(Command::new(&self.bin).args(args), &[], Instant::now() + limit)
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::TimedOut => Failure { silent: true, ..failed("it did not answer in time".into()) },
                _ => failed(e.to_string()),
            })?;
        if !output.status.success() {
            let said = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let error = serde_json::from_str::<Value>(&said).ok().map(|v| v["error"].clone());
            let field = |name: &str| error.as_ref().and_then(|e| e[name].as_str()).map(str::to_string);
            return Err(Failure {
                silent: false,
                code: field("code").unwrap_or_default(),
                why: field("message").unwrap_or(if said.is_empty() { output.status.to_string() } else { said }),
            });
        }
        if output.stdout.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&output.stdout).map_err(|e| failed(format!("its answer is not JSON: {e}")))
    }

    fn ask(&self, args: &[&str]) -> Result<Value> {
        let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        self.call(&args, self.ask).map_err(|f| anyhow!("herdr: {}", f.why))
    }

    /// The agents in all panes.
    pub fn agents(&self) -> Result<Vec<PaneAgent>> {
        let answer = self.ask(&["agent", "list"])?;
        let Some(agents) = answer["result"]["agents"].as_array() else { bail!("herdr: its list of agents is not readable") };
        // One that cannot be read could be the agent looked for.
        agents.iter().map(|a| pane_agent(a).context("herdr: its list of agents is not readable")).collect()
    }

    pub fn focus(&self, tab: &str) -> Result<()> {
        self.ask(&["tab", "focus", tab]).map(drop)
    }

    /// Shows the tab with the window of a crew; without one it opens a tab and starts `frag` there.
    pub fn show_crew(&self, frag: &Path, session: &str, cwd: &str, label: &str) -> Result<()> {
        // The window names its crew with its state (`report_crew`).
        if let Some(open) = self.agents()?.into_iter().find(|a| a.crew.as_deref() == Some(session)) {
            return self.focus(&open.tab);
        }
        let answer = self.ask(&["tab", "create", "--workspace", &self.workspace, "--cwd", cwd, "--label", &tab_label(label), "--no-focus"])?;
        let id = |of: &str, name: &str| answer["result"][of][name].as_str().map(str::to_string);
        let (Some(tab), Some(pane)) = (id("tab", "tab_id"), id("root_pane", "pane_id")) else { bail!("herdr: it named no tab") };
        let frag = frag.to_str().context("the path of frag is not UTF-8")?.replace('\'', r"'\''");
        if let Err(error) = self.ask(&["pane", "run", &pane, &format!("'{frag}' crew open {session} && exit")]) {
            // Nothing runs in it.
            let _ = self.ask(&["tab", "close", &tab]);
            return Err(error);
        }
        self.focus(&tab)
    }

    /// Gives the tab a new label, unless somebody else named it: it has one of the `known` ones, which are frag's.
    /// Whether it has the label now.
    pub fn rename_tab(&self, tab: &str, known: &[String], label: &str) -> Result<bool> {
        let answer = self.ask(&["tab", "get", tab])?;
        let now = answer["result"]["tab"]["label"].as_str().unwrap_or_default();
        if now == label || !known.iter().any(|k| k == now) { return Ok(now == label); }
        self.ask(&["tab", "rename", tab, label]).map(|_| true)
    }

    /// The label of the tab this frag runs in follows the title of its crew.
    pub fn rename_own_tab(&self, before: &str, label: &str) -> Result<()> {
        let Some(tab) = &self.tab else { return Ok(()) };
        self.rename_tab(tab, &[tab_label(before)], &tab_label(label)).map(drop)
    }

    /// Tells what the crew shown in this pane does. The newest report counts, in whatever order they arrive.
    pub fn report_crew(&self, session: &str, solo: bool, title: &str, state: RunState, message: &str, seq: i64) -> Result<()> {
        let Some(pane) = &self.pane else { return Ok(()) };
        let kind = if solo { SOLO } else { CREW };
        let state = match state {
            RunState::Works | RunState::Starting => "working",
            RunState::NeedsYou => "blocked",
            RunState::Idle | RunState::Done => "idle",
        };
        let seq = seq.to_string();
        self.ask(&["pane", "report-agent", pane, "--source", "frag", "--agent", kind, "--state", state, "--message", message,
            "--agent-session-id", session, "--seq", &seq])?;
        self.ask(&["pane", "report-metadata", pane, "--source", "frag", "--agent", kind, "--title", title,
            "--token", &format!("{TOKEN}={session}"), "--seq", &seq]).map(drop)
    }

    /// This pane shows no crew any more.
    pub fn release_crew(&self, solo: bool, seq: i64) -> Result<()> {
        let Some(pane) = &self.pane else { return Ok(()) };
        let kind = if solo { SOLO } else { CREW };
        let seq = seq.to_string();
        let cleared = self.ask(&["pane", "report-metadata", pane, "--source", "frag", "--agent", kind, "--clear-title",
            "--clear-token", TOKEN, "--seq", &seq]);
        self.ask(&["pane", "release-agent", pane, "--source", "frag", "--agent", kind, "--seq", &seq]).and(cleared).map(drop)
    }

    /// Opens a tab for the plan and starts the agent there under `name`. It never starts twice: a tab
    /// in which no agent came up is closed, and only a confirmed close counts as nothing started.
    pub fn open_agent(&self, plan: &OpenPlan, name: &str, label: &str) -> Result<Started> {
        let tab_args: [&OsStr; 9] = ["tab".as_ref(), "create".as_ref(), "--workspace".as_ref(), self.workspace.as_ref(),
            "--cwd".as_ref(), plan.cwd.as_os_str(), "--label".as_ref(), label.as_ref(), "--no-focus".as_ref()];
        let answer = match self.call(&tab_args, self.ask) {
            Ok(answer) => answer,
            Err(f) => return Ok(Started::Nothing(f.why)),
        };
        let id = |of: &str, name: &str| answer["result"][of][name].as_str().map(str::to_string);
        let (Some(tab), Some(pane)) = (id("tab", "tab_id"), id("root_pane", "pane_id")) else {
            return Ok(Started::Nothing("it named no tab".into()));
        };
        let started = PaneAgent {
            pane: pane.clone(), tab, name: name.to_string(), agent: Some(plan.agent), cwd: plan.cwd.clone(),
            native_id: plan.native_id().map(str::to_string), crew: None, state: None,
        };
        let mut args: Vec<&OsStr> = ["agent", "start", name, "--kind", plan.agent.as_str(), "--pane", &pane, "--"]
            .into_iter().map(OsStr::new).collect();
        args.extend(plan.args.iter().map(|a| a.as_os_str()));
        let failure = match self.call(&args, self.start) {
            Ok(_) => return Ok(Started::Tab(started)),
            // It is there and asks something first.
            Err(f) if f.code == "agent_not_ready" => return Ok(Started::Tab(started)),
            Err(f) => f,
        };
        // herdr gave up waiting, yet the agent may be in the pane.
        if !failure.silent && self.agents().is_ok_and(|agents| agents.iter().any(|a| a.pane == pane)) {
            return Ok(Started::Tab(started));
        }
        Ok(match self.ask(&["tab", "close", &started.tab]) {
            Ok(_) => Started::Nothing(failure.why),
            Err(e) => Started::Stuck(started, format!("{}; {e:#}", failure.why)),
        })
    }
}

/// A session's title as frag writes it on a tab.
pub fn tab_label(title: &str) -> String { title.chars().take(40).collect() }

fn pane_agent(agent: &Value) -> Option<PaneAgent> {
    let text = |name: &str| agent[name].as_str().unwrap_or_default().to_string();
    let name = text("name");
    let kind = AgentKind::parse(&text("agent")).or_else(|| name.rsplit_once('-').and_then(|(_, a)| AgentKind::parse(a)));
    let session = &agent["agent_session"];
    Some(PaneAgent {
        pane: agent["pane_id"].as_str()?.to_string(),
        tab: agent["tab_id"].as_str()?.to_string(),
        agent: kind,
        cwd: Path::new(agent["cwd"].as_str().or(agent["foreground_cwd"].as_str()).unwrap_or_default()).to_path_buf(),
        native_id: (session["kind"] == "id").then(|| session["value"].as_str().map(str::to_string)).flatten(),
        crew: agent["tokens"][TOKEN].as_str().map(str::to_string),
        state: match agent["agent_status"].as_str() {
            Some("working") => Some(RunState::Works),
            Some("blocked") => Some(RunState::NeedsYou),
            Some("idle") => Some(RunState::Idle),
            Some("done") => Some(RunState::Done),
            _ => None,
        },
        name,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A `herdr` that logs what it is asked and answers from files (`tests/fixtures/herdr`).
    pub(crate) struct Stub {
        dir: tempfile::TempDir,
    }

    impl Stub {
        /// Answers as herdr does: no agent runs, a new tab is `w1:t2` with the pane `w1:p2`.
        pub(crate) fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/herdr");
            std::os::unix::fs::symlink(fixture, dir.path().join("herdr")).unwrap();
            let stub = Stub { dir };
            stub.list(&[]);
            stub.answer("tab.create.json", r#"{"id":"cli","result":{"type":"tab_created",
                "tab":{"tab_id":"w1:t2","workspace_id":"w1","agent_status":"unknown"},
                "root_pane":{"pane_id":"w1:p2","tab_id":"w1:t2","agent_status":"unknown"}}}"#);
            stub
        }

        pub(crate) fn path(&self, file: &str) -> PathBuf {
            self.dir.path().join(file)
        }

        /// Every call with its arguments as herdr got them.
        pub(crate) fn argv(&self) -> Vec<Vec<std::ffi::OsString>> {
            use std::os::unix::ffi::OsStringExt;
            let mut calls = vec![Vec::new()];
            for arg in std::fs::read(self.path("argv")).unwrap_or_default().split(|&b| b == 0) {
                match arg {
                    b"\x1e" => calls.push(Vec::new()),
                    _ => calls.last_mut().unwrap().push(std::ffi::OsString::from_vec(arg.to_vec())),
                }
            }
            calls
        }

        pub(crate) fn herdr(&self) -> Herdr {
            let env = |name: &str| match name {
                "HERDR_ENV" => Some("1".to_string()),
                "HERDR_WORKSPACE_ID" => Some("w1".to_string()),
                "HERDR_PANE_ID" => Some("w1:p9".to_string()),
                "HERDR_TAB_ID" => Some("w1:t9".to_string()),
                _ => None,
            };
            Herdr::from_env(env, self.dir.path().join("herdr")).unwrap()
        }

        pub(crate) fn answer(&self, file: &str, text: &str) {
            std::fs::write(self.dir.path().join(file), text).unwrap();
        }

        /// What `agent list` says from now on: (tab number, name, status, native id).
        pub(crate) fn list(&self, agents: &[(u8, &str, &str, Option<&str>)]) {
            self.answer("agent.list.json", &Self::listing(agents));
        }

        pub(crate) fn listing(agents: &[(u8, &str, &str, Option<&str>)]) -> String {
            let agents: Vec<_> = agents.iter().map(|(n, name, status, native)| {
                let mut agent = serde_json::json!({"terminal_id": format!("term_{n}"), "workspace_id": "w1",
                    "tab_id": format!("w1:t{n}"), "pane_id": format!("w1:p{n}"), "focused": false, "revision": 1,
                    "agent_status": status, "cwd": "/w"});
                if !name.is_empty() {
                    agent["name"] = (*name).into();
                    agent["agent"] = name.rsplit('-').next().unwrap().into();
                }
                if let Some(id) = native {
                    agent["agent"] = "claude".into();
                    agent["agent_session"] = serde_json::json!({"source": "herdr", "agent": "claude", "kind": "id", "value": id});
                }
                agent
            }).collect();
            serde_json::json!({"id": "cli", "result": {"type": "agent_list", "agents": agents}}).to_string()
        }

        /// The calls so far. frag closes only a tab it has just made, ever.
        pub(crate) fn calls(&self) -> Vec<String> {
            let log = std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default();
            assert!(!log.lines().any(|l| (l.contains("close") && l != "tab close w1:t2") || l.starts_with("server")), "{log}");
            log.lines().map(str::to_string).collect()
        }
    }

    #[test]
    fn agent_start_preserves_every_argument_boundary() {
        use crate::open::OpenKind;

        let stub = Stub::new();
        let message = format!("Before\n\n\t'quoted' \"text\" {}\n", "x".repeat(90_000));
        let plan = OpenPlan {
            session: None, agent: AgentKind::Codex, cwd: "/a folder".into(),
            kind: OpenKind::New { handoff: false }, link: None, from: None, private: false,
            args: vec!["--".into(), message.into(), "".into()], workspace: "personal".into(),
        };
        assert!(matches!(stub.herdr().open_agent(&plan, "label", "A label").unwrap(), Started::Tab(_)));
        let all = stub.argv();
        assert_eq!(&all[0][5], plan.cwd.as_os_str());
        assert_eq!(&all[1][8..], plan.args);
    }

    #[test]
    fn outside_herdr_there_is_no_herdr() {
        let env = |pairs: &'static [(&str, &str)]| {
            Herdr::from_env(move |name| pairs.iter().find(|p| p.0 == name).map(|p| p.1.to_string()), "herdr".into())
        };
        assert!(env(&[]).is_none());
        assert!(env(&[("HERDR_WORKSPACE_ID", "w1")]).is_none());
        assert!(env(&[("HERDR_ENV", "0"), ("HERDR_WORKSPACE_ID", "w1")]).is_none());
        assert!(env(&[("HERDR_ENV", "1")]).is_none());
        assert!(env(&[("HERDR_ENV", "1"), ("HERDR_WORKSPACE_ID", "w1")]).is_some());
    }

    #[test]
    fn the_listed_agents_and_their_states() {
        let stub = Stub::new();
        stub.list(&[(2, "frag-0123abcd-claude", "working", Some("n1")), (3, "frag-0123abcd-codex", "blocked", None),
            (4, "a-agy", "idle", None), (5, "b-claude", "done", None), (6, "c-claude", "unknown", None), (7, "", "idle", None)]);
        let agents = stub.herdr().agents().unwrap();
        let states: Vec<_> = agents.iter().map(|a| a.state).collect();
        use RunState::{Done, Idle, NeedsYou, Works};
        assert_eq!(states, [Some(Works), Some(NeedsYou), Some(Idle), Some(Done), None, Some(Idle)]);
        let first = &agents[0];
        assert_eq!((first.pane.as_str(), first.tab.as_str(), first.name.as_str()), ("w1:p2", "w1:t2", "frag-0123abcd-claude"));
        assert_eq!((first.agent, first.native_id.as_deref()), (Some(AgentKind::Claude), Some("n1")));
        assert_eq!((agents[1].agent, agents[5].agent, agents[5].name.as_str()), (Some(AgentKind::Codex), None, ""));
    }

    #[test]
    fn a_crew_gets_one_tab_and_reports_its_state() {
        let stub = Stub::new();
        let herdr = stub.herdr();
        herdr.show_crew(Path::new("/opt/it's/frag"), "0123abcd", "/w", "login flow").unwrap();
        assert_eq!(stub.calls(), ["agent list", "tab create --workspace w1 --cwd /w --label login flow --no-focus",
            r"pane run w1:p2 '/opt/it'\''s/frag' crew open 0123abcd && exit", "tab focus w1:t2"]);

        herdr.report_crew("0123abcd", false, "login flow", RunState::NeedsYou, "needs you", 7).unwrap();
        herdr.release_crew(false, 8).unwrap();
        assert_eq!(stub.calls()[4..], ["pane report-agent w1:p9 --source frag --agent crew --state blocked --message needs you \
            --agent-session-id 0123abcd --seq 7", "pane report-metadata w1:p9 --source frag --agent crew --title login flow --token frag=0123abcd --seq 7",
            "pane report-metadata w1:p9 --source frag --agent crew --clear-title --clear-token frag --seq 8", "pane release-agent w1:p9 --source frag --agent crew --seq 8"]);

        // It shows it now: no second tab.
        stub.answer("agent.list.json", r#"{"result":{"agents":[{"pane_id":"w1:p5","tab_id":"w1:t5","agent":"crew","agent_status":"working",
            "title":"login flow","tokens":{"frag":"0123abcd"}}]}}"#);
        herdr.show_crew(Path::new("/opt/frag"), "0123abcd", "/w", "login flow").unwrap();
        assert_eq!(stub.calls()[8..], ["agent list", "tab focus w1:t5"]);
    }

    #[test]
    fn a_tab_is_renamed_only_while_its_label_is_frags() {
        let stub = Stub::new();
        let herdr = stub.herdr();
        let known = ["new Claude session".to_string()];
        let label = |label: &str| stub.answer("tab.get.json", &serde_json::json!({"result": {"tab": {"tab_id": "w1:t2", "label": label}}}).to_string());
        for (now, renamed) in [("new Claude session", true), ("mine", false), ("login flow", false)] {
            label(now);
            let before = stub.calls().len();
            assert_eq!(herdr.rename_tab("w1:t2", &known, "login flow").unwrap(), now != "mine");
            assert_eq!(stub.calls()[before + 1..].iter().any(|c| c == "tab rename w1:t2 login flow"), renamed, "{now}");
        }
        label("old");
        herdr.rename_own_tab("old", "new").unwrap();
        assert_eq!(stub.calls().last().unwrap(), "tab rename w1:t9 new");
    }

    #[test]
    fn a_tab_in_which_no_crew_started_is_closed() {
        let stub = Stub::new();
        stub.answer("pane.run.err", "no");
        assert!(stub.herdr().show_crew(Path::new("/opt/frag"), "0123abcd", "/w", "login flow").is_err());
        assert_eq!(stub.calls().last().unwrap(), "tab close w1:t2");
    }

    #[test]
    fn an_unreadable_agent_makes_the_list_an_error() {
        let stub = Stub::new();
        stub.answer("agent.list.json", r#"{"result":{"agents":[{"pane_id":"p"}]}}"#);
        assert!(stub.herdr().agents().is_err());
    }

    #[test]
    fn an_error_of_herdr_is_told() {
        let stub = Stub::new();
        stub.answer("tab.focus.err", r#"{"id":"cli","error":{"code":"tab_not_found","message":"no such tab"}}"#);
        assert_eq!(stub.herdr().focus("w1:t9").unwrap_err().to_string(), "herdr: no such tab");
        assert_eq!(stub.calls(), ["tab focus w1:t9"]);
    }
}
