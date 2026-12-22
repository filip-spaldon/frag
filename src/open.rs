//! How a frag session opens in an agent (design §4): the arguments of the agent's own program,
//! the link to its native session, and the run in the user's terminal.

use crate::config::{Config, Paths};
use crate::model::{AgentKind, now_ms};
use crate::store::{Store, segment_id};
use crate::{launch, setup};
use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params};
use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// Why a plan with a handoff or news and no message is refused; the dialog then asks for one.
pub const NEEDS_MESSAGE: &str = "write a first message to hand over";

#[derive(Clone, Debug, PartialEq)]
pub enum OpenKind {
    New { handoff: bool },
    Continue { native_id: String, news: bool },
}

#[derive(Clone, Debug)]
pub struct OpenPlan {
    pub session: Option<String>,
    pub agent: AgentKind,
    pub cwd: PathBuf,
    pub kind: OpenKind,
    /// Stored as a link when the agent starts.
    pub link: Option<String>,
    pub args: Vec<OsString>,
}

/// The current native session of an agent in a frag session.
#[derive(Clone, Debug)]
pub struct Native {
    pub native_id: String,
    pub cwd: String,
    pub turns: i64,
    pub last_activity_at: Option<i64>,
    /// Another agent worked since.
    pub news: bool,
}

/// The newest segment of the agent, when its native file is still there.
pub fn current(store: &Store, session: &str, agent: AgentKind) -> Result<Option<Native>> {
    let row: Option<(String, String, Native)> = store.conn.query_row(
        "SELECT g.transcript_path, g.id, g.native_id, g.cwd, g.turns, g.last_activity_at,
                EXISTS (SELECT 1 FROM segments o WHERE o.session_id=g.session_id AND o.agent<>g.agent
                        AND COALESCE(o.last_activity_at, o.started_at, 0) > COALESCE(g.last_activity_at, g.started_at, 0))
         FROM segments g WHERE g.session_id=?1 AND g.agent=?2 ORDER BY g.position DESC LIMIT 1",
        [session, agent.as_str()],
        |r| Ok((r.get(0)?, r.get(1)?, Native {
            native_id: r.get(2)?, cwd: r.get(3)?, turns: r.get(4)?, last_activity_at: r.get(5)?, news: r.get(6)?,
        })),
    ).optional()?;
    Ok(row.filter(|(file, _, _)| Path::new(file).exists()).map(|(_, _, native)| native))
}

/// Reads only: the link is stored by `run`, so a plan that is not run leaves nothing.
pub fn plan(paths: &Paths, store: &Store, session: Option<&str>, agent: AgentKind, cwd: &Path,
            message: Option<&str>, news: bool) -> Result<OpenPlan> {
    let (mut cwd, mut handoff, mut native) = (cwd.to_path_buf(), false, None);
    if let Some(sid) = session {
        let row = store.session(sid)?;
        if row.status == "trashed" {
            bail!("session is in the trash; restore it first");
        }
        native = current(store, sid, agent)?;
        handoff = native.is_none() && !row.chain.is_empty();
        // A native session is resumed in its own folder.
        let folder = native.as_ref().map(|n| n.cwd.clone()).filter(|c| !c.is_empty()).unwrap_or(row.cwd);
        if !folder.is_empty() {
            cwd = folder.into();
        }
    }
    if !cwd.is_dir() {
        bail!("folder does not exist: {}", cwd.display());
    }
    let kind = match native {
        Some(n) => OpenKind::Continue { news: news && n.news, native_id: n.native_id },
        None => OpenKind::New { handoff },
    };
    let linked = matches!(kind, OpenKind::New { handoff: true } | OpenKind::Continue { news: true, .. });
    if linked && !setup::registered(paths, agent) {
        bail!("frag is not set up in {}: run frag setup", agent.name());
    }
    let link = linked.then(|| uuid::Uuid::new_v4().simple().to_string()[..8].to_string());
    let line = link.as_deref().map(|l| format!("[frag:{l}] Call the frag tool session_handoff with link \"{l}\" first."));
    let message = message.filter(|m| !m.trim().is_empty());
    let text = match (&line, message) {
        (Some(line), Some(message)) => Some(format!("{line}\n\n{message}")),
        (None, message) => message.map(str::to_string),
        // Without a message only a new Claude or Codex session takes it, as a start option.
        (Some(_), None) if matches!(kind, OpenKind::New { .. }) && agent != AgentKind::Agy => None,
        (Some(_), None) => bail!(NEEDS_MESSAGE),
    };

    let mut args: Vec<OsString> = Vec::new();
    match (&kind, agent) {
        (OpenKind::New { .. }, AgentKind::Claude) => args.extend(["--session-id".into(), uuid::Uuid::new_v4().to_string().into()]),
        (OpenKind::New { .. }, _) => {}
        (OpenKind::Continue { native_id, .. }, _) => {
            let resume = match agent {
                AgentKind::Claude => "--resume",
                AgentKind::Codex => "resume",
                AgentKind::Agy => "--conversation",
            };
            args.extend([resume.into(), native_id.into()]);
        }
    }
    match (text, line) {
        (Some(text), _) if agent == AgentKind::Agy => args.push(format!("--prompt-interactive={text}").into()),
        (Some(text), _) => args.extend(["--".into(), text.into()]),
        (None, Some(line)) if agent == AgentKind::Claude => args.extend(["--append-system-prompt".into(), line.into()]),
        (None, Some(line)) => {
            let value = match codex_instructions(paths)? {
                Some(own) => format!("{own}\n\n{line}"),
                None => line,
            };
            args.extend(["-c".into(), format!("developer_instructions={}", toml::Value::from(value)).into()]);
        }
        (None, None) => {}
    }
    Ok(OpenPlan { session: session.map(str::to_string), agent, cwd, kind, link, args })
}

/// The user's own `developer_instructions`: the start option replaces them, so frag joins both.
fn codex_instructions(paths: &Paths) -> Result<Option<String>> {
    let file = paths.agent_root(AgentKind::Codex).join("config.toml");
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
    };
    let config: toml::Table = toml::from_str(&text).with_context(|| format!("reading {}", file.display()))?;
    Ok(config.get("developer_instructions").and_then(toml::Value::as_str).filter(|v| !v.trim().is_empty()).map(str::to_string))
}

impl OpenPlan {
    /// The native session the agent will run, when it is known before the start.
    fn native_id(&self) -> Option<&str> {
        match &self.kind {
            OpenKind::Continue { native_id, .. } => Some(native_id),
            OpenKind::New { .. } if self.agent == AgentKind::Claude => self.args.get(1).and_then(|id| id.to_str()),
            OpenKind::New { .. } => None,
        }
    }
}

/// The item after which the handoff of a return starts: the last one of the native session, or
/// earlier when another agent's later work was indexed before it.
fn news_since(store: &Store, session: &str, segment: &str) -> Result<i64> {
    Ok(store.conn.query_row(
        "WITH own AS (SELECT COALESCE(MAX(id), 0) AS id, COALESCE(MAX(ts), 0) AS ts FROM items WHERE segment_id=?2)
         SELECT MIN(own.id, COALESCE((SELECT MIN(i.id) - 1 FROM items i JOIN segments g ON g.id=i.segment_id
                                      WHERE g.session_id=?1 AND g.id<>?2 AND i.ts>own.ts), own.id))
         FROM own",
        [session, segment], |r| r.get(0))?)
}

fn store_link(store: &Store, plan: &OpenPlan) -> Result<()> {
    let (Some(link), Some(session)) = (&plan.link, &plan.session) else { return Ok(()) };
    let since = match &plan.kind {
        OpenKind::Continue { native_id, .. } => news_since(store, session, &segment_id(plan.agent, native_id))?,
        OpenKind::New { .. } => 0,
    };
    store.conn.execute(
        "INSERT INTO agent_links(link, session_id, agent, native_id, since_item, created_at) VALUES(?1,?2,?3,?4,?5,?6)",
        params![link, session, plan.agent.as_str(), plan.native_id(), since, now_ms()],
    )?;
    Ok(())
}

/// Runs the agent in this terminal until it ends, then gives the terminal back as it was. The
/// program is started from PATH with the environment frag has, as a terminal would.
pub fn run(paths: &Paths, store: &Store, cfg: &Config, plan: &OpenPlan) -> Result<ExitStatus> {
    let _open = match &plan.session {
        Some(sid) => {
            if launch::is_session_active(paths, sid) {
                bail!("session is already open in another frag window");
            }
            Some(launch::ActiveSessionLock::try_acquire_agent(paths, sid, plan.agent)?)
        }
        None => None,
    };
    let binary = &cfg.agent(plan.agent).binary;
    // Stored first: the agent asks for its handoff as soon as it runs.
    store_link(store, plan)?;
    let terminal = Terminal::save();
    let status = Command::new(binary).args(&plan.args).current_dir(&plan.cwd).spawn().and_then(|mut child| child.wait());
    terminal.restore();
    if status.is_err() {
        store.conn.execute("DELETE FROM agent_links WHERE link=?1", [&plan.link])?;
    }
    status.with_context(|| format!("starting {binary}"))
}

/// What an agent may leave behind when it ends or crashes: modes of the terminal driver, the
/// foreground group, and escape modes of the emulator.
struct Terminal {
    modes: Option<libc::termios>,
    flags: libc::c_int,
    previous: [libc::sighandler_t; 2],
}

/// Alternate screen (without moving the cursor), mouse, focus and paste reports, keyboard
/// protocols, application keys, charset, scroll region, attributes and cursor.
const RESET: &str = "\x1b[?1047l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1004l\
    \x1b[?2004l\x1b[?2026l\x1b[<u\x1b[>4m\x1b[?1l\x1b>\x1b(B\x1b7\x1b[r\x1b8\x1b[0m\x1b[0 q\x1b[?25h";

extern "C" fn keep_running(_: libc::c_int) {}

impl Terminal {
    fn save() -> Self {
        // ctrl+c and ctrl+\\ are for the agent. A handler, not SIG_IGN: the agent gets the default.
        let handler = keep_running as *const () as libc::sighandler_t;
        // SAFETY: plain calls on the standard input; the handler does nothing.
        unsafe {
            let previous = [libc::signal(libc::SIGINT, handler), libc::signal(libc::SIGQUIT, handler)];
            let mut modes: libc::termios = std::mem::zeroed();
            let modes = (libc::tcgetattr(libc::STDIN_FILENO, &mut modes) == 0).then_some(modes);
            Terminal { modes, flags: libc::fcntl(libc::STDIN_FILENO, libc::F_GETFL), previous }
        }
    }

    fn restore(self) {
        // SAFETY: as above; SIGTTOU is ignored while the foreground group is taken back.
        unsafe {
            if let Some(modes) = &self.modes {
                let ttou = libc::signal(libc::SIGTTOU, libc::SIG_IGN);
                libc::tcsetpgrp(libc::STDIN_FILENO, libc::getpgrp());
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, modes);
                libc::signal(libc::SIGTTOU, ttou);
                if self.flags >= 0 {
                    libc::fcntl(libc::STDIN_FILENO, libc::F_SETFL, self.flags);
                }
                // Replies to the agent's last queries are not the user's keys.
                libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
            }
            libc::signal(libc::SIGINT, self.previous[0]);
            libc::signal(libc::SIGQUIT, self.previous[1]);
        }
        if std::io::stdout().is_terminal() {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(RESET.as_bytes()).and_then(|()| out.flush());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SegmentMeta;
    use crate::store::SegmentUpsert;
    use std::os::unix::fs::PermissionsExt;

    const OLD: &str = "019f0000-0000-7000-8000-000000000001";
    const NEW: &str = "019f0000-0000-7000-8000-000000000002";

    struct Fx {
        dir: tempfile::TempDir,
        paths: Paths,
        store: Store,
    }

    impl Fx {
        /// A temporary home with frag set up in every agent.
        fn new() -> Self {
            let fx = Self::bare();
            for agent in AgentKind::ALL {
                std::fs::create_dir_all(fx.paths.agent_root(agent)).unwrap();
            }
            let plan = setup::plan(&fx.paths, &AgentKind::ALL, false).unwrap();
            setup::apply(&fx.paths, &plan).unwrap();
            fx
        }

        fn bare() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::with_home(dir.path());
            paths.ensure().unwrap();
            Fx { paths, store: Store::open_in_memory().unwrap(), dir }
        }

        fn folder(&self) -> String {
            self.dir.path().to_string_lossy().into_owned()
        }

        /// A native session of `agent` with its file, attached to `session` or to a new one.
        fn native(&self, session: Option<&str>, agent: AgentKind, id: &str, at: i64) -> String {
            let file = self.dir.path().join(format!("{agent}-{id}"));
            std::fs::write(&file, "").unwrap();
            let meta = SegmentMeta { last_activity_at: Some(at), ..Default::default() };
            let segment = self.store.upsert_segment(&SegmentUpsert {
                agent, native_id: id, transcript_path: &file.to_string_lossy(), cwd: &self.folder(), meta: &meta,
            }).unwrap();
            match session {
                Some(sid) => {
                    self.store.attach_segment(&segment, sid).unwrap();
                    sid.to_string()
                }
                None => self.store.ensure_session_for_segment(&segment).unwrap(),
            }
        }

        fn plan(&self, session: Option<&str>, agent: AgentKind, message: Option<&str>, news: bool) -> Result<OpenPlan> {
            plan(&self.paths, &self.store, session, agent, self.dir.path(), message, news)
        }

        fn links(&self) -> i64 {
            self.store.conn.query_row("SELECT COUNT(*) FROM agent_links", [], |r| r.get(0)).unwrap()
        }
    }

    fn args(plan: &OpenPlan) -> Vec<String> {
        plan.args.iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    fn line(plan: &OpenPlan) -> String {
        let link = plan.link.as_deref().unwrap();
        assert!(link.len() == 8 && link.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{link}");
        format!("[frag:{link}] Call the frag tool session_handoff with link \"{link}\" first.")
    }

    /// The id frag chose for a new Claude session.
    fn chosen(plan: &OpenPlan) -> String {
        let id = args(plan)[1].clone();
        assert!(crate::adapters::valid_native_id(&id), "{id}");
        id
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn argument_table() {
        use AgentKind::{Agy, Claude, Codex};
        let fx = Fx::new();
        // With neither a handoff nor news: a new session without history, and a plain continue.
        for (agent, message, expected) in [
            (Claude, Some("fix it"), vec!["--", "fix it"]),
            (Claude, None, vec![]),
            (Codex, Some("fix it"), vec!["--", "fix it"]),
            (Codex, None, vec![]),
            (Agy, Some("fix it"), vec!["--prompt-interactive=fix it"]),
            (Agy, None, vec![]),
        ] {
            let p = fx.plan(None, agent, message, true).unwrap();
            assert_eq!((p.kind.clone(), p.link.clone(), p.session.clone()), (OpenKind::New { handoff: false }, None, None));
            let mut got = args(&p);
            if agent == Claude {
                assert_eq!(got[..2], ["--session-id".to_string(), chosen(&p)]);
                got.drain(..2);
            }
            assert_eq!(got, strings(&expected), "{agent} {message:?}");
        }
        for (agent, resume) in [(Claude, vec!["--resume", OLD]), (Codex, vec!["resume", OLD]), (Agy, vec!["--conversation", OLD])] {
            let fx = Fx::new();
            let sid = fx.native(None, agent, OLD, 10);
            for message in [Some("fix it"), None] {
                // Nobody else worked in between: asking for news adds nothing.
                let p = fx.plan(Some(&sid), agent, message, true).unwrap();
                assert_eq!(p.kind, OpenKind::Continue { native_id: OLD.into(), news: false });
                assert_eq!(p.link, None);
                let mut expected = strings(&resume);
                match message {
                    Some(m) if agent == Agy => expected.push(format!("--prompt-interactive={m}")),
                    Some(m) => expected.extend(strings(&["--", m])),
                    None => {}
                }
                assert_eq!(args(&p), expected, "{agent} {message:?}");
            }
            // News: the link line, an empty line, the message.
            fx.native(Some(&sid), if agent == Claude { Codex } else { Claude }, NEW, 20);
            let p = fx.plan(Some(&sid), agent, Some("fix it"), true).unwrap();
            assert_eq!(p.kind, OpenKind::Continue { native_id: OLD.into(), news: true });
            let text = format!("{}\n\nfix it", line(&p));
            let mut expected = strings(&resume);
            if agent == Agy {
                expected.push(format!("--prompt-interactive={text}"));
            } else {
                expected.extend(strings(&["--", &text]));
            }
            assert_eq!(args(&p), expected);
            // News alone would spend a turn the user did not ask for.
            assert_eq!(fx.plan(Some(&sid), agent, None, true).unwrap_err().to_string(), NEEDS_MESSAGE);
            let p = fx.plan(Some(&sid), agent, None, false).unwrap();
            assert_eq!((args(&p), p.link), (strings(&resume), None), "news can be left out");
        }
        // A handoff to a new session, with and without a message.
        for agent in [Claude, Codex, Agy] {
            let fx = Fx::new();
            let sid = fx.native(None, if agent == Claude { Codex } else { Claude }, OLD, 10);
            let p = fx.plan(Some(&sid), agent, Some("fix it"), true).unwrap();
            assert_eq!(p.kind, OpenKind::New { handoff: true });
            let text = format!("{}\n\nfix it", line(&p));
            match agent {
                Claude => assert_eq!(args(&p), strings(&["--session-id", &chosen(&p), "--", &text])),
                Codex => assert_eq!(args(&p), strings(&["--", &text])),
                Agy => assert_eq!(args(&p), [format!("--prompt-interactive={text}")]),
            }
            let alone = fx.plan(Some(&sid), agent, None, true);
            match agent {
                Claude => {
                    let p = alone.unwrap();
                    assert_eq!(args(&p), strings(&["--session-id", &chosen(&p), "--append-system-prompt", &line(&p)]));
                }
                Codex => {
                    let p = alone.unwrap();
                    assert_eq!(args(&p), ["-c".to_string(), format!("developer_instructions={}", toml::Value::from(line(&p)))]);
                }
                Agy => assert_eq!(alone.unwrap_err().to_string(), NEEDS_MESSAGE),
            }
            assert_eq!(fx.links(), 0, "a plan stores nothing");
        }
    }

    #[test]
    fn message_cannot_become_an_option() {
        const EVIL: &str = "--dangerously-skip-permissions";
        for agent in AgentKind::ALL {
            let fx = Fx::new();
            let sid = fx.native(None, agent, OLD, 10);
            fx.native(Some(&sid), if agent == AgentKind::Claude { AgentKind::Codex } else { AgentKind::Claude }, NEW, 20);
            for (session, news) in [(None, false), (Some(sid.as_str()), false), (Some(sid.as_str()), true)] {
                let got = args(&fx.plan(session, agent, Some(EVIL), news).unwrap());
                let holding: Vec<usize> = (0..got.len()).filter(|&i| got[i].contains(EVIL)).collect();
                assert_eq!(holding, [got.len() - 1], "{got:?}");
                if agent == AgentKind::Agy {
                    assert!(got[got.len() - 1].starts_with("--prompt-interactive="), "{got:?}");
                } else {
                    assert_eq!(got[got.len() - 2], "--", "{got:?}");
                }
            }
        }
    }

    #[test]
    fn no_message_means_no_turn() {
        let fx = Fx::new();
        let config = fx.paths.agent_root(AgentKind::Codex).join("config.toml");
        let registered = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, format!("developer_instructions = \"Be \\\"brief\\\".\\nAlways.\"\n{registered}")).unwrap();
        let sid = fx.native(None, AgentKind::Agy, OLD, 10);

        let claude = fx.plan(Some(&sid), AgentKind::Claude, Some("  \n"), false).unwrap();
        assert_eq!(args(&claude), strings(&["--session-id", &chosen(&claude), "--append-system-prompt", &line(&claude)]));

        let codex = fx.plan(Some(&sid), AgentKind::Codex, None, false).unwrap();
        let got = args(&codex);
        assert_eq!((got.len(), got[0].as_str()), (2, "-c"));
        let value = got[1].strip_prefix("developer_instructions=").unwrap();
        let parsed: toml::Table = toml::from_str(&format!("v = {value}")).unwrap();
        assert_eq!(parsed["v"].as_str().unwrap(), format!("Be \"brief\".\nAlways.\n\n{}", line(&codex)));
    }

    #[test]
    fn current_native_session_is_the_newest_segment_of_the_agent() {
        let fx = Fx::new();
        let sid = fx.native(None, AgentKind::Claude, OLD, 10);
        fx.native(Some(&sid), AgentKind::Claude, NEW, 20);
        fx.native(Some(&sid), AgentKind::Codex, OLD, 15);
        let p = fx.plan(Some(&sid), AgentKind::Claude, None, false).unwrap();
        assert_eq!(p.kind, OpenKind::Continue { native_id: NEW.into(), news: false });
        assert!(!current(&fx.store, &sid, AgentKind::Claude).unwrap().unwrap().news);
        assert!(current(&fx.store, &sid, AgentKind::Codex).unwrap().unwrap().news);
        assert!(current(&fx.store, &sid, AgentKind::Agy).unwrap().is_none());
    }

    #[test]
    fn unregistered_agent_cannot_take_a_handoff() {
        let fx = Fx::bare();
        let sid = fx.native(None, AgentKind::Claude, OLD, 10);
        let err = fx.plan(Some(&sid), AgentKind::Codex, Some("go"), false).unwrap_err();
        assert_eq!(err.to_string(), "frag is not set up in Codex: run frag setup");
        fx.native(Some(&sid), AgentKind::Codex, NEW, 20);
        let err = fx.plan(Some(&sid), AgentKind::Claude, Some("go"), true).unwrap_err();
        assert_eq!(err.to_string(), "frag is not set up in Claude: run frag setup");
        let p = fx.plan(Some(&sid), AgentKind::Claude, Some("go"), false).unwrap();
        assert_eq!(args(&p), strings(&["--resume", OLD, "--", "go"]));
    }

    #[test]
    fn missing_native_file_offers_new_with_handoff() {
        let fx = Fx::new();
        let sid = fx.native(None, AgentKind::Codex, OLD, 10);
        std::fs::remove_file(fx.dir.path().join(format!("codex-{OLD}"))).unwrap();
        assert!(current(&fx.store, &sid, AgentKind::Codex).unwrap().is_none());
        let p = fx.plan(Some(&sid), AgentKind::Codex, None, true).unwrap();
        assert_eq!(p.kind, OpenKind::New { handoff: true });
        assert!(p.link.is_some());
    }

    #[test]
    fn missing_folder_is_an_error_with_the_path() {
        let fx = Fx::new();
        let gone = fx.dir.path().join("gone");
        let err = plan(&fx.paths, &fx.store, None, AgentKind::Claude, &gone, None, false).unwrap_err();
        assert_eq!(err.to_string(), format!("folder does not exist: {}", gone.display()));
        let sid = fx.native(None, AgentKind::Claude, OLD, 10);
        fx.store.conn.execute("UPDATE segments SET cwd=?1", [gone.to_string_lossy()]).unwrap();
        for agent in [AgentKind::Claude, AgentKind::Codex] {
            let err = fx.plan(Some(&sid), agent, None, false).unwrap_err();
            assert_eq!(err.to_string(), format!("folder does not exist: {}", gone.display()));
        }
    }

    #[test]
    fn a_link_is_stored_only_when_the_agent_starts() {
        let fx = Fx::new();
        let sid = fx.native(None, AgentKind::Claude, OLD, 10);
        fx.store.insert_items(&segment_id(AgentKind::Claude, OLD), &[crate::model::ParsedItem {
            source_ref: "1".into(), kind: crate::model::ItemKind::User, text: Some("hi".into()),
            tool: None, ts: Some(10), starts_turn: true,
        }]).unwrap();
        let stub = fx.dir.path().join("agent");
        std::fs::write(&stub, "#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$@\" > ran\nexit 3\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut cfg = Config::default();
        cfg.agents.codex.binary = fx.dir.path().join("missing").to_string_lossy().into_owned();
        cfg.agents.claude.binary = stub.to_string_lossy().into_owned();

        let p = fx.plan(Some(&sid), AgentKind::Codex, None, false).unwrap();
        let err = run(&fx.paths, &fx.store, &cfg, &p).unwrap_err();
        assert!(err.to_string().starts_with("starting "), "{err:#}");
        assert_eq!(fx.links(), 0);

        fx.native(Some(&sid), AgentKind::Codex, NEW, 20);
        let p = fx.plan(Some(&sid), AgentKind::Claude, Some("go"), true).unwrap();
        assert_eq!(run(&fx.paths, &fx.store, &cfg, &p).unwrap().code(), Some(3));
        let row: (String, String, String, i64) = fx.store.conn.query_row(
            "SELECT session_id, agent, native_id, since_item FROM agent_links WHERE link=?1", [&p.link],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!((row.0.as_str(), row.1.as_str(), row.2.as_str()), (sid.as_str(), "claude", OLD));
        assert!(row.3 > 0, "news starts after the last item of this session");
        let ran = std::fs::read_to_string(fx.dir.path().join("ran")).unwrap();
        assert!(ran.starts_with(&format!("{}\n--resume\n{OLD}\n--\n[frag:", fx.folder())), "{ran}");

        let p = fx.plan(Some(&sid), AgentKind::Claude, None, false).unwrap();
        let held = launch::ActiveSessionLock::try_acquire_agent(&fx.paths, &sid, AgentKind::Claude).unwrap();
        assert_eq!(launch::running_agents(&fx.paths, &sid), [AgentKind::Claude]);
        assert!(launch::active_session_ids(&fx.paths).contains(&sid));
        let err = run(&fx.paths, &fx.store, &cfg, &p).unwrap_err();
        assert!(err.to_string().contains("already open in another frag window"), "{err:#}");
        drop(held);
    }
}
