//! herdr-app (SPEC, "In herdr-app"): a window over the terminals of herdr-core (`hc`). frag keeps its own hosts there and opens
//! tabs that show them, so an agent outlives its tab, and the same agent can be reached from a phone. What runs in a
//! tab says what it does itself, with `OSC 7501`.

use crate::host::{HostInfo, RunState};
use crate::query_child::QueryChild;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The label of a terminal frag opened: which host or crew it shows.
const VIEW: &str = "frag.view";
/// How long one question may take.
const ASK: Duration = Duration::from_secs(5);
/// How long the window may take to show a terminal that has just started.
const APPEARS: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 3000 });
/// A terminal gets the environment of the login shell. What frag was started with goes along, as far as it says
/// where frag and the agents keep their things.
const CARRIED: [&str; 10] = ["HOME", "PATH", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR", "CLAUDE_CONFIG_DIR", "CODEX_HOME", "COPILOT_HOME"];

#[derive(Clone, Debug)]
pub struct HerdrApp {
    core: PathBuf,
    app: PathBuf,
    /// The terminal this frag runs in.
    terminal: String,
    carried: Vec<(OsString, OsString)>,
}

/// What a tab shows: the command line of frag that shows it.
pub struct View {
    pub key: String,
    cwd: PathBuf,
    args: Vec<OsString>,
}

impl View {
    pub fn agent(dir: &Path, host: &HostInfo) -> Self {
        let args = ["host".into(), "--dir".into(), dir.into(), "--id".into(), OsString::from(&host.id), "view".into()];
        View { key: host.id.clone(), cwd: host.cwd.clone(), args: args.into() }
    }

    pub fn crew(session: &str, cwd: &str) -> Self {
        View { key: format!("crew-{session}"), cwd: cwd.into(), args: ["crew", "open", session].map(OsString::from).into() }
    }
}

impl HerdrApp {
    /// The herdr-app this frag runs in. In a herdr inside of it, that one counts.
    pub fn current() -> Option<Self> {
        Self::from_env(|name| std::env::var_os(name), "herdr-core".into(), "herdr-app".into())
    }

    fn from_env(var: impl Fn(&str) -> Option<OsString>, core: PathBuf, app: PathBuf) -> Option<Self> {
        if var("HERDR_ENV").is_some_and(|v| v == "1") { return None; }
        let terminal = var("HC_TERMINAL_ID")?.into_string().ok().filter(|t| !t.is_empty())?;
        let carried = CARRIED.iter().filter_map(|name| Some((OsString::from(name), var(name)?))).collect();
        Some(HerdrApp { core, app, terminal, carried })
    }

    /// Shows the view in a tab beside this one, in the one that shows it already or in a new one. False when it is to be
    /// shown here: there is no window, or who typed is not in front of it.
    pub fn show(&self, frag: &Path, view: &View) -> bool {
        self.space().is_some_and(|space| self.tab(frag, view, &space).is_ok())
    }

    fn tab(&self, frag: &Path, view: &View, space: &str) -> Result<()> {
        let label = format!("{VIEW}={}", view.key);
        let listed = ask(&self.core, &["ls", "--label", &label, "--json"])?;
        if let Some(open) = listed["terminals"][0]["address"].as_str() { return self.focus(open); }
        let mut run: Vec<OsString> = ["run", "--bg", "--json", "--no-parent", "--no-notify", "--rm", "--label", &label, "--label"]
            .map(OsString::from).into();
        run.extend([format!("herdr.space={space}").into(), "--cwd".into(), view.cwd.clone().into(), "--".into(), "/usr/bin/env".into()]);
        run.extend(self.carried.iter().map(|(name, value)| [name.as_os_str(), value].join(OsStr::new("="))));
        run.push(frag.into());
        run.extend(view.args.iter().cloned());
        run.extend(["--back".into(), OsString::from(&self.terminal)]);
        let started = ask(&self.core, &run).and_then(|started| Ok(started["address"].as_str().context("herdr-core named no terminal")?.to_owned()));
        let new = &match started {
            Ok(new) => new,
            Err(e) => {
                // It may have started all the same, and would take the view from the window that shows it now.
                let left = ask(&self.core, &["ls", "--label", &label, "--json"]).unwrap_or_default();
                for one in left["terminals"].as_array().into_iter().flatten().filter_map(|t| t["address"].as_str()) {
                    let _ = ask(&self.core, &["kill", one]);
                }
                return Err(e);
            }
        };
        let until = Instant::now() + APPEARS;
        loop {
            match self.focus(new) {
                Ok(()) => return Ok(()),
                // Nobody sees it: what it was to show is shown here.
                Err(e) if Instant::now() >= until => {
                    let _ = ask(&self.core, &["kill", new]);
                    return Err(e);
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    /// Goes to the tab frag was in, when a view that it opened ends in front of the user.
    pub fn back(&self, terminal: &str) {
        if self.space().is_some() { let _ = self.focus(terminal); }
    }

    fn focus(&self, terminal: &str) -> Result<()> {
        ask(&self.app, &["do", "pane.focus", &serde_json::json!({"terminal": terminal}).to_string()]).map(drop)
    }

    /// The space of this terminal, when the window has it in the pane with the focus. Else the keys came from somewhere
    /// else: a terminal attached with `hc attach`, as from a phone.
    fn space(&self) -> Option<String> {
        let focused = ask(&self.app, &["status"]).ok()?["focused_pane"].as_str()?.to_owned();
        let listed = ask(&self.app, &["ls"]).ok()?;
        listed["spaces"].as_array()?.iter().find(|space| {
            space["tabs"].as_array().into_iter().flatten().flat_map(|tab| tab["terminals"].as_array().into_iter().flatten())
                .any(|t| t["terminal"] == self.terminal.as_str() && t["pane"] == focused.as_str())
        })?["id"].as_str().map(str::to_owned)
    }
}

fn ask<S: AsRef<OsStr>>(program: &Path, args: &[S]) -> Result<Value> {
    let output = QueryChild::output(Command::new(program).args(args), &[], Instant::now() + ASK)
        .with_context(|| format!("asking {}", program.display()))?;
    if !output.status.success() { bail!("{} said no", program.display()); }
    serde_json::from_slice(&output.stdout).with_context(|| format!("the answer of {} is not JSON", program.display()))
}

/// What a program writes to its terminal to say what it does. `None` takes it back.
pub fn report(state: Option<RunState>) -> &'static str {
    match state {
        None => "\x1b]7501;state=clear\x1b\\",
        Some(RunState::Works | RunState::Starting) => "\x1b]7501;state=working:app=frag\x1b\\",
        Some(RunState::NeedsYou) => "\x1b]7501;state=blocked:app=frag\x1b\\",
        Some(RunState::Idle) => "\x1b]7501;state=idle:app=frag\x1b\\",
        Some(RunState::Done) => "\x1b]7501;state=done:app=frag\x1b\\",
    }
}

/// Names the terminal; its tab is called after it.
pub fn title(text: &str) -> String {
    format!("\x1b]2;{}\x1b\\", text.chars().filter(|c| !c.is_control()).take(80).collect::<String>())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// `herdr-core` and `herdr-app` that log what they are asked and answer from files (`tests/fixtures/herdr-app`).
    pub(crate) struct Stub {
        dir: tempfile::TempDir,
    }

    impl Stub {
        /// frag runs in `t11`, in the focused pane `p11` of the space `sp1`; a new terminal is `t12`.
        pub(crate) fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/herdr-app");
            for name in ["herdr-core", "herdr-app"] { std::os::unix::fs::symlink(&fixture, dir.path().join(name)).unwrap(); }
            let stub = Stub { dir };
            stub.answer("ls", r#"{"spaces":[{"id":"sp0","machine":null,"tabs":[{"id":"tb0","terminals":[{"terminal":"t1","pane":"p1"}]}]},
                {"id":"sp1","machine":null,"tabs":[{"id":"tb1","active":true,"terminals":[{"terminal":"t11","pane":"p11","status":null}]}]}],"recent":[]}"#);
            stub.focused("p11");
            stub.open(None);
            stub.answer("run", r#"{"address":"t12","agent":"frag","cwd":"/w","state":"live","turn":0}"#);
            stub.answer("do", r#"{"ok":true}"#);
            stub
        }

        pub(crate) fn answer(&self, call: &str, text: &str) { std::fs::write(self.dir.path().join(format!("{call}.json")), text).unwrap(); }

        pub(crate) fn focused(&self, pane: &str) { self.answer("status", &serde_json::json!({"focused_pane": pane}).to_string()); }

        /// The terminal that shows what is asked for.
        pub(crate) fn open(&self, terminal: Option<&str>) {
            let list: Vec<_> = terminal.iter().map(|t| serde_json::json!({"address": t, "state": "live"})).collect();
            self.answer("core.ls", &serde_json::json!({"hidden_finished": 0, "terminals": list}).to_string());
        }

        /// A `run` leaves this terminal, whatever it answers.
        fn starts(&self, terminal: &str) {
            self.answer("started", &serde_json::json!({"terminals": [{"address": terminal, "state": "live"}]}).to_string());
        }

        pub(crate) fn app(&self) -> HerdrApp {
            let env = |name: &str| match name {
                "HC_TERMINAL_ID" => Some("t11".into()),
                "XDG_DATA_HOME" => Some("/a home/data".into()),
                _ => None,
            };
            HerdrApp::from_env(env, self.dir.path().join("herdr-core"), self.dir.path().join("herdr-app")).unwrap()
        }

        /// The calls that change something.
        pub(crate) fn calls(&self) -> Vec<String> {
            let log = std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default();
            log.lines().filter(|l| !["herdr-app ls", "herdr-app status"].contains(l) && !l.starts_with("herdr-core ls")).map(str::to_owned).collect()
        }
    }

    const FOCUS: &str = r#"herdr-app do pane.focus {"terminal":"t12"}"#;

    #[test]
    fn a_view_gets_one_tab_beside_frag() {
        let stub = Stub::new();
        let view = View::crew("0123abcd", "/a folder");
        assert!(stub.app().show(Path::new("/opt/frag"), &view));
        assert_eq!(stub.calls(), ["herdr-core run --bg --json --no-parent --no-notify --rm --label frag.view=crew-0123abcd \
            --label herdr.space=sp1 --cwd /a folder -- /usr/bin/env XDG_DATA_HOME=/a home/data /opt/frag crew open 0123abcd --back t11", FOCUS]);
        stub.open(Some("t12"));
        assert!(stub.app().show(Path::new("/opt/frag"), &view));
        assert_eq!(stub.calls()[2..], [FOCUS], "no second tab");
    }

    #[test]
    fn who_does_not_sit_at_the_window_gets_it_here() {
        let stub = Stub::new();
        let shown = || stub.app().show(Path::new("/opt/frag"), &View::crew("0123abcd", "/w"));
        stub.focused("p1");
        assert!(!shown());
        stub.app().back("t1");
        // The window is closed.
        stub.answer("status", "Connection refused");
        assert!(!shown());
        assert!(stub.calls().is_empty(), "{:?}", stub.calls());
    }

    #[test]
    fn a_tab_that_never_shows_up_is_taken_back() {
        let stub = Stub::new();
        stub.answer("do", "no such pane");
        assert!(!stub.app().show(Path::new("/opt/frag"), &View::crew("0123abcd", "/w")));
        assert_eq!(stub.calls().last().unwrap(), "herdr-core kill t12");
    }

    #[test]
    fn a_tab_whose_start_went_wrong_is_taken_back_too() {
        let stub = Stub::new();
        // It started, and the answer got lost.
        stub.answer("run", "too late");
        stub.starts("t12");
        assert!(!stub.app().show(Path::new("/opt/frag"), &View::crew("0123abcd", "/w")));
        assert_eq!(stub.calls()[1..], ["herdr-core kill t12"]);
    }

    #[test]
    fn a_view_that_ends_goes_back() {
        let stub = Stub::new();
        stub.app().back("t1");
        assert_eq!(stub.calls(), [r#"herdr-app do pane.focus {"terminal":"t1"}"#]);
    }

    #[test]
    fn where_frag_runs() {
        let of = |pairs: &'static [(&str, &str)]| HerdrApp::from_env(
            move |name| pairs.iter().find(|p| p.0 == name).map(|p| p.1.into()), "herdr-core".into(), "herdr-app".into());
        assert!(of(&[]).is_none() && of(&[("HC_TERMINAL_ID", "")]).is_none());
        assert!(of(&[("HC_TERMINAL_ID", "t1")]).is_some());
        assert!(of(&[("HC_TERMINAL_ID", "t1"), ("HERDR_ENV", "1")]).is_none());
    }

    #[test]
    fn a_title_is_one_line() { assert_eq!(title("fix\x1b]\nit"), "\x1b]2;fix]it\x1b\\"); }
}
