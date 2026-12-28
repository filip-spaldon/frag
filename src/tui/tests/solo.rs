//! Solo in the dialog, the settings, its window and the list. Nothing here starts an agent.

use super::*;
use crate::crew::db::{Command, SavedState};
use crate::crew::def::{COORDINATOR, RoleDef, SOLO, tests::names_roles};
use crate::crew::runner::Runner;
use crate::live::{Live, ModelInfo};
use crate::tui::open_dialog::Focus;
use serde_json::json;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// A Solo session in the session of `login_flow` that no process runs.
fn solo_session() -> (Fx, String, PathBuf) {
    let (mut f, _, folder) = login_flow();
    f.app.ctx.cfg.frag.agents = AgentKind::ALL.map(|agent| agent.as_str().to_owned()).to_vec();
    let paths = f.app.ctx.paths.clone();
    let open = || Store::open(&paths.db).unwrap();
    let def = CrewDef::solo(&f.app.ctx.cfg).unwrap();
    let sid = Runner::create(open(), &paths, def, SOLO, None, &folder).unwrap().session().to_string();
    f.app.ctx.store = open();
    f.app.ctx.store.rename_session(&sid, "build it").unwrap();
    event(&f.app, &sid, Kind::User, "add the button");
    f.app.hosts = Some(f.dir.path().join("hosts"));
    f.app.poll_running();
    f.app.reload();
    select(&mut f.app, &sid);
    (f, sid, folder)
}

/// Its window, with a process that takes what it is told, and models to choose from.
struct Solo { f: Fx, sid: String, runner: Store }

fn solo() -> Solo {
    let (mut f, sid, folder) = solo_session();
    crew_host(&mut f, &sid, &folder);
    let runner = Store::open(&f.app.ctx.paths.db).unwrap();
    catalogs(&mut f.app);
    f.app.show_crew(&sid, false);
    Solo { f, sid, runner }
}

fn catalogs(app: &mut App) {
    let fake = crate::live::tests::Fake::default();
    let model = |id: &str, efforts: &[&str], default: bool| ModelInfo { id: id.into(), efforts: efforts.iter().map(|e| e.to_string()).collect(), default, ..Default::default() };
    fake.catalogs.lock().unwrap().insert(AgentKind::Claude, vec![model("opus", &["low", "high"], true), model("sonnet", &["low"], false)]);
    fake.catalogs.lock().unwrap().insert(AgentKind::Codex, vec![model("gpt-5", &["high", "xhigh"], true), model("gpt-6", &["high", "xhigh"], false)]);
    app.live = Live::with(std::sync::Arc::new(fake));
}

/// Waits until the lists of these agents are there.
fn listed(app: &mut App, agents: &[AgentKind]) {
    let end = Instant::now() + Duration::from_secs(10);
    let (paths, cfg) = (app.ctx.paths.clone(), app.ctx.cfg.clone());
    while agents.iter().any(|agent| matches!(app.live.models(*agent), crate::live::State::Loading)) {
        assert!(Instant::now() < end, "no list");
        app.live.tick(&paths, &cfg, &crate::live::Need { quota: Vec::new(), models: agents.to_vec() }, crate::model::now_ms());
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Nothing on the screen speaks of what Solo does not have. "Crew" as a choice of the dialog is one.
#[track_caller]
fn plain_words(out: &str) {
    let out: String = out.lines().map(|line| if line.contains("Open in") || line.contains("Instructions") { line.replace("Crew", "") } else { line.to_owned() }).collect::<Vec<_>>().join("\n");
    assert_eq!(names_roles(&out), None, "{out}");
}

impl Solo {
    fn see(&mut self, w: u16, h: u16) -> String {
        look(&mut self.f.app);
        render(&mut self.f.app, w, h)
    }

    /// Writes a line and sends it.
    fn types(&mut self, line: &str) {
        type_str(&mut self.f.app, line);
        self.f.app.on_key(code(KeyCode::Enter));
    }

    fn key(&mut self, key: KeyCode) { self.f.app.on_key(code(key)); }

    fn said(&self) -> String { self.f.app.msg.as_ref().map_or_else(String::new, |msg| msg.text.clone()) }

    /// The next command its process gets.
    fn told(&mut self) -> Command {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some((id, command)) = db::take(&self.runner.conn, &self.sid).unwrap() {
                db::finish(&self.runner.conn, id, &Ok(())).unwrap();
                if command == Command::Wake { continue; }
                return command;
            }
            assert!(Instant::now() < end, "nothing was sent: {:?}", self.said());
            std::thread::sleep(Duration::from_millis(10));
            self.f.app.tick_crew();
        }
    }

    /// The role it is told to change, with its new agent, model and effort.
    fn set(&mut self) -> (String, AgentKind, String, String) {
        let told = self.told();
        // The window reads that it is done. Nothing is saved, so what it shows is the definition again.
        self.see(120, 30);
        match told {
            Command::SetRole { name, role: Some(role) } => (name, role.agent, role.model, role.effort),
            other => panic!("{other:?}"),
        }
    }

    fn told_nothing(&mut self) {
        std::thread::sleep(Duration::from_millis(50));
        look(&mut self.f.app);
        while let Some((id, command)) = db::take(&self.runner.conn, &self.sid).unwrap() {
            assert_eq!(command, Command::Wake);
            db::finish(&self.runner.conn, id, &Ok(())).unwrap();
        }
    }
}

fn set(name: &str, agent: AgentKind, model: &str, effort: &str) -> (String, AgentKind, String, String) { (name.into(), agent, model.into(), effort.into()) }

fn solo_def(app: &App) -> &CrewDef { open_form(app).solo.as_ref().unwrap() }

/// Who leads, then who helps.
fn agents(def: &CrewDef) -> Vec<AgentKind> { std::iter::once(def.roles[COORDINATOR].agent).chain(def.helpers().map(|(_, helper)| helper.agent)).collect() }

#[test]
fn the_dialog_offers_solo_with_an_agent_that_can_call_the_others() {
    use AgentKind::{Agy, Claude, Codex, Copilot};
    let (mut f, _, folder) = login_flow();
    f.app.cwd = folder.to_string_lossy().into_owned();
    f.app.ctx.cfg.frag.agents = AgentKind::ALL.map(|agent| agent.as_str().to_owned()).to_vec();
    f.app.open_dialog(None);
    open_in(&mut f.app, "Solo");
    let out = render(&mut f.app, 120, 30);
    let line = |out: &str, label: &str| out.lines().find(|line| line.contains(label)).unwrap_or_else(|| panic!("no {label}: {out}")).to_string();
    assert!(line(&out, "Open in").find("Agy") < line(&out, "Open in").find("Solo") && line(&out, "Open in").find("Solo") < line(&out, "Open in").find("Crew"), "{out}");
    assert!(["Agent     Claude", "can call Codex, Agy and Copilot", "Mode      ask", "new session", "Message"].iter().all(|text| out.contains(text)) && !out.contains("Preset"), "{out}");
    assert_eq!(agents(solo_def(&f.app)), [Claude, Codex, Agy, Copilot]);
    to_field(&mut f.app, Focus::Lead);
    f.app.on_key(code(KeyCode::Right));
    assert_eq!(agents(solo_def(&f.app)), [Codex, Claude, Agy, Copilot]);
    assert!(render(&mut f.app, 120, 30).contains("can call Claude, Agy and Copilot"));
    for (w, h) in SIZES {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("Solo") && out.contains("Message"), "{w}x{h}: {out}");
        plain_words(&out);
    }
    type_str(&mut f.app, "go");
    f.app.on_key(code(KeyCode::Enter));
    let Some(Pending::NewCrew(new)) = &f.app.pending else { panic!("nothing starts: {}", render(&mut f.app, 120, 30)) };
    assert!(new.name == SOLO && new.session.is_none() && new.solo.as_ref().is_some_and(|def| def.solo && agents(def) == [Codex, Claude, Agy, Copilot]), "{:?}", new.solo);
}

#[test]
fn solo_in_the_dialog_has_only_the_enabled_agents_and_stays_without_crews() {
    let (mut f, sid, folder) = login_flow();
    f.app.cwd = folder.to_string_lossy().into_owned();
    crews_off(&mut f);
    f.app.ctx.cfg.frag.agents = vec!["claude".into(), "codex".into()];
    for session in [None, Some(sid.as_str())] {
        f.app.open_dialog(session);
        open_in(&mut f.app, "Solo");
        for (w, h) in SIZES {
            let out = render(&mut f.app, w, h);
            assert!(out.contains("Solo") && !out.contains("Crew") && !out.contains("Agy"), "{w}x{h}: {out}");
        }
        let out = render(&mut f.app, 120, 30);
        assert!(out.contains(if session.is_some() { "goes on in this session" } else { "new session" }), "{out}");
        f.app.on_key(code(KeyCode::Esc));
    }
}

#[test]
fn a_session_goes_from_solo_to_a_crew_and_back() {
    let (mut f, sid, _) = solo_session();
    let session = sid.clone();
    f.app.crew_calls.start = std::sync::Arc::new(move |_, dir, _| {
        let info = HostInfo { kind: crate::host::HostKind::Crew, ..crate::running::tests::info("c1", Some(&session), AgentKind::Claude, dir) };
        crate::running::tests::put(dir, &info);
        Ok(info)
    });
    let paths = f.app.ctx.paths.clone();
    let runner = Store::open(&paths.db).unwrap();
    // Does what the process does with the word it gets.
    let turned = |f: &mut Fx| {
        let end = Instant::now() + Duration::from_secs(20);
        while f.app.crew_calls.under_way > 0 {
            assert!(Instant::now() < end, "no answer: {}", render(&mut f.app, 120, 30));
            if let Some((id, command)) = db::take(&runner.conn, &sid).unwrap() {
                if let Command::Become { name, def } = command {
                    let saved = db::load(&runner.conn, &sid).unwrap();
                    let state = SavedState { state: saved.state, def: &def, flow: &saved.flow, recorder: None, runtime: saved.runtime };
                    db::checkpoint(&runner.conn, &sid, &state).unwrap();
                    db::set_name(&runner.conn, &sid, &name).unwrap();
                }
                db::finish(&runner.conn, id, &Ok(())).unwrap();
            }
            std::thread::sleep(Duration::from_millis(5));
            f.app.tick_crew();
        }
    };
    f.app.open_dialog(Some(&sid));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Solo•") && out.contains("continue · Claude") && !out.contains("can call"), "{out}");
    plain_words(&out);
    open_in(&mut f.app, "Crew");
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("new crew") && out.contains("Preset    default"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    turned(&mut f);
    assert!(matches!(f.app.screen, Screen::Crew(_)) && !db::is_solo(&f.app.ctx.store.conn, &sid).unwrap(), "{}", render(&mut f.app, 120, 30));
    f.app.screen = Screen::List;
    f.app.poll_running();
    f.app.reload();
    f.app.open_dialog(Some(&sid));
    assert!(render(&mut f.app, 120, 30).contains("Crew•"));
    open_in(&mut f.app, "Solo");
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("goes on in this session") && out.contains("can call Codex"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    turned(&mut f);
    assert!(matches!(f.app.screen, Screen::Crew(_)) && db::is_solo(&f.app.ctx.store.conn, &sid).unwrap(), "{}", render(&mut f.app, 120, 30));
}

#[test]
fn the_list_marks_solo_and_crews_turned_off_leave_it_running() {
    let (mut f, sid, folder) = solo_session();
    let row = |app: &mut App| render(app, 160, 16).lines().find(|line| line.contains("build it")).unwrap().to_string();
    assert!(row(&mut f.app).contains(" S ") && !row(&mut f.app).contains(" W "), "{}", row(&mut f.app));
    crew_host(&mut f, &sid, &folder);
    crews_off(&mut f);
    f.app.reload();
    // Its state still shows, and `enter` goes straight to it.
    crew_does(&mut f.app, &sid, db::State::Works);
    assert!(row(&mut f.app).contains("works"), "{}", row(&mut f.app));
    select(&mut f.app, &sid);
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(f.app.screen, Screen::Crew(_)) && f.app.dialog.is_none(), "{}", render(&mut f.app, 120, 30));
    f.app.screen = Screen::List;
    crate::config::set_crew(&f.app.ctx.paths, true).unwrap();
    f.app.ctx.cfg.frag.crew = true;
    f.app.on_key(ch(','));
    while !matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Crew) { f.app.on_key(code(KeyCode::Right)); }
    f.app.on_key(code(KeyCode::Up));
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("crews are off") && !out.contains("stop 1"), "{out}");
    assert!(crate::host::crew::find(f.app.hosts.as_ref().unwrap(), &sid).is_some());
    let help = { f.app.on_key(code(KeyCode::Esc)); f.app.on_key(ch('?')); render(&mut f.app, 120, 50) };
    assert!(help.contains("C X A G W S") && help.contains("crew, Solo"), "{help}");
}

fn solo_settings(app: &mut App) {
    app.on_key(ch(','));
    while !matches!(&app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Solo) { app.on_key(code(KeyCode::Right)); }
}

#[test]
fn settings_solo_saves_the_agent_the_helper_and_the_mode() {
    use AgentKind::Codex;
    let mut f = fx();
    crews_off(&mut f);
    catalogs(&mut f.app);
    let saved = |app: &App| CrewDef::solo(&Config::load(&app.ctx.paths).unwrap()).unwrap();
    solo_settings(&mut f.app);
    for (w, h) in SIZES {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("Agent") && out.contains("Solo"), "{w}x{h}: {out}");
    }
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Helper Codex") && !out.contains("Agy") && out.contains("Mode") && out.contains("enter Edit"), "{out}");
    select_row(&mut f.app, "Agent");
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Agent · Solo") && out.contains("Model") && out.contains("Effort") && !out.contains("Access"), "{out}");
    plain_words(&out);
    f.app.on_key(code(KeyCode::Right));
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(agents(&saved(&f.app))[0], Codex, "the two change places: {}", render(&mut f.app, 120, 30));
    assert!(render(&mut f.app, 120, 30).contains("saved Solo"));
    select_row(&mut f.app, "Mode");
    let before = saved(&f.app).mode;
    f.app.on_key(code(KeyCode::Enter));
    assert!(saved(&f.app).mode != before || render(&mut f.app, 120, 30).contains("Bypass never asks"));
    for _ in 0..5 {
        if render(&mut f.app, 120, 30).contains("Solo: Bypass never asks") { break; }
        f.app.on_key(ch('m'));
    }
    plain_words(&render(&mut f.app, 120, 30));
    f.app.on_key(ch('y'));
    assert_eq!(saved(&f.app).mode, Mode::Bypass);
}

#[test]
fn a_broken_solo_table_says_so_in_its_tab_only() {
    let mut f = fx();
    std::fs::create_dir_all(&f.app.ctx.paths.config_dir).unwrap();
    std::fs::write(f.app.ctx.paths.config_dir.join("config.toml"), "[solo]\nagent = \"nobody\"\n").unwrap();
    f.app.ctx.cfg = Config::load(&f.app.ctx.paths).unwrap();
    solo_settings(&mut f.app);
    let out = render(&mut f.app, 160, 30);
    assert!(out.contains("nobody") && !out.contains("Helper"), "{out}");
    f.app.on_key(code(KeyCode::Right));
    assert!(!render(&mut f.app, 160, 30).contains("nobody"));
}

#[test]
fn agent_opens_the_agent_and_its_helper() {
    use AgentKind::Codex;
    let mut s = solo();
    // The head and the footer of the conversation.
    for (w, h) in SIZES {
        let out = s.see(w, h);
        plain_words(&format!("{}\n{}", out.lines().next().unwrap(), out.trim_end().lines().last().unwrap()));
    }
    s.types("/agent");
    for (w, h) in SIZES {
        let out = s.see(w, h);
        assert!(out.contains("❯ Claude") && out.contains("enter Change") && out.contains("agents of this session"), "{w}x{h}: {out}");
        plain_words(&out);
    }
    let out = s.see(120, 30);
    let row = |out: &str, agent: &str| out.lines().rfind(|line| line.contains(agent)).unwrap().to_owned();
    assert!(row(&out, "Claude").contains("leads") && row(&out, "Codex").contains("helper") && !out.contains("preset") && !out.contains("Turn off"), "{out}");
    // The conversation stays above it.
    assert!(out.contains("add the button"), "{out}");
    // Neither of the two is saved as a preset or turned off.
    s.f.app.on_key(ch('s'));
    s.f.app.on_key(ch('x'));
    s.told_nothing();
    // The one that leads has nobody to change places with.
    s.key(KeyCode::Left);
    s.key(KeyCode::Enter);
    s.told_nothing();
    // The two change places with one command, so that neither changes alone.
    s.key(KeyCode::Down);
    let out = s.see(120, 30);
    assert!(out.contains("❯ Codex") && out.contains("enter Make it lead"), "{out}");
    s.key(KeyCode::Enter);
    // Until it is done the list shows what comes.
    let out = s.see(120, 30);
    assert!(row(&out, "Codex").contains("helper → leads") && row(&out, "Claude").contains("leads → helper"), "{out}");
    plain_words(&out);
    assert_eq!(s.set(), set(COORDINATOR, Codex, "", ""));
    // One that helps has only a model, an effort and more.
    s.key(KeyCode::Down);
    s.key(KeyCode::Right);
    s.key(KeyCode::Enter);
    let out = s.see(120, 30);
    assert!(out.contains("Codex · model"), "{out}");
    plain_words(&out);
}

#[test]
fn roles_is_no_command_of_solo() {
    let mut s = solo();
    type_str(&mut s.f.app, "/");
    let out = s.see(120, 40);
    assert!(out.contains("/agent") && out.contains("/model") && !out.contains("/roles"), "{out}");
    plain_words(&out);
    s.key(KeyCode::Esc);
    for _ in 0..2 { s.key(KeyCode::Backspace); }
    s.types("/roles");
    assert!(s.said().contains("unknown command"), "{}", s.said());
    s.told_nothing();
}

#[test]
fn model_and_effort_apply_a_typed_word() {
    use AgentKind::{Claude, Codex};
    let mut s = solo();
    listed(&mut s.f.app, &[Claude, Codex]);
    s.types("/model sonnet");
    assert_eq!(s.set(), set(COORDINATOR, Claude, "sonnet", ""));
    assert_eq!(s.said(), "Claude: sonnet");
    s.types("/model codex gpt-6");
    assert_eq!(s.set(), set("codex", Codex, "gpt-6", ""));
    assert_eq!(s.said(), "Codex: gpt-6");
    s.types("/effort high");
    assert_eq!(s.set(), set(COORDINATOR, Claude, "", "high"));
    s.types("/effort codex xhigh");
    assert_eq!(s.set(), set("codex", Codex, "", "xhigh"));
    s.types("/model nothing");
    assert!(s.said().contains("no model 'nothing' here: opus, sonnet"), "{}", s.said());
    s.types("/effort codex low");
    assert!(s.said().contains("no effort 'low' here: default, high, xhigh"), "{}", s.said());
    s.told_nothing();
}

#[test]
fn model_and_effort_without_a_word_give_a_list() {
    use AgentKind::{Claude, Codex};
    let mut s = solo();
    s.types("/model");
    listed(&mut s.f.app, &[Claude]);
    for (w, h) in SIZES {
        let out = s.see(w, h);
        assert!(out.contains("opus") || h < 10, "{w}x{h}: {out}");
        plain_words(&out);
    }
    let out = s.see(120, 30);
    assert!(out.contains("sonnet") && out.contains("in use") && out.contains("Claude · model"), "{out}");
    s.key(KeyCode::Down);
    s.key(KeyCode::Enter);
    assert_eq!(s.set(), set(COORDINATOR, Claude, "sonnet", ""));
    s.types("/effort codex");
    listed(&mut s.f.app, &[Codex]);
    let out = s.see(120, 30);
    assert!(out.contains("xhigh") && out.contains("Codex · effort"), "{out}");
    s.key(KeyCode::Down);
    s.key(KeyCode::Enter);
    assert_eq!(s.set(), set("codex", Codex, "", "high"));
    s.types("/model codex");
    s.key(KeyCode::Esc);
    s.told_nothing();
}

#[test]
fn without_a_list_a_typed_model_is_taken_as_it_is() {
    let mut s = solo();
    let fake = crate::live::tests::Fake::default();
    *fake.models.lock().unwrap() = Some("not signed in".into());
    s.f.app.live = Live::with(std::sync::Arc::new(fake));
    s.types("/model");
    listed(&mut s.f.app, &[AgentKind::Claude]);
    let out = s.see(120, 30);
    assert!(out.contains("unavailable: not signed in"), "{out}");
    s.key(KeyCode::Esc);
    s.types("/model opus-9");
    assert_eq!(s.set(), set(COORDINATOR, AgentKind::Claude, "opus-9", ""));
}

#[test]
fn a_word_typed_before_the_list_is_there_waits_for_it() {
    let mut s = solo();
    // Nothing has asked for the lists yet.
    s.types("/effort high");
    s.types("/model sonnet");
    assert!(s.said().contains("loading the models"), "{}", s.said());
    s.told_nothing();
    listed(&mut s.f.app, &[AgentKind::Claude]);
    assert_eq!(s.set(), set(COORDINATOR, AgentKind::Claude, "", "high"));
    // Sonnet has only the effort low, so the other one does not go with it.
    assert_eq!(s.set(), set(COORDINATOR, AgentKind::Claude, "sonnet", ""));
    s.types("/model bogus");
    assert!(s.said().contains("no model 'bogus' here"), "{}", s.said());
    s.told_nothing();
}

#[test]
fn a_model_that_is_not_in_the_list_stays_in_use() {
    let mut s = solo();
    let mut def = CrewDef::solo(&s.f.app.ctx.cfg).unwrap();
    def.roles.get_mut(COORDINATOR).unwrap().model = "opus-4".into();
    s.runner.conn.execute("UPDATE crews SET def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&def).unwrap(), &s.sid]).unwrap();
    let sid = s.sid.clone();
    s.f.app.show_crew(&sid, false);
    listed(&mut s.f.app, &[AgentKind::Claude]);
    s.types("/model");
    let out = s.see(120, 30);
    // The head has it too.
    let row = |text: &str| out.lines().skip(1).find(|line| line.contains(text)).unwrap_or_else(|| panic!("no {text}: {out}")).to_owned();
    assert!(row("opus-4").contains("in use · not in the list") && !row("sonnet").contains("in use"), "{out}");
    s.key(KeyCode::Enter);
    s.told_nothing();
}

#[test]
fn what_two_agents_did_in_one_turn_is_told_of_each() {
    let s = solo();
    let write = |s: &Solo, entry: db::Entry| db::event(&s.runner.conn, &s.sid, entry).unwrap();
    let takes = write(&s, db::Entry::new(Kind::User, "add a list"));
    for (agent, out) in [("claude", 1_000), ("codex", 3_000)] {
        let turn = write(&s, db::Entry::new(Kind::Turn, "add a list").role(COORDINATOR).with(json!({"takes": takes, "agent": agent})));
        write(&s, db::Entry::new(Kind::Command, "cargo build").role(COORDINATOR).parent(turn).with(json!({"exit": 0})));
        write(&s, db::Entry::new(Kind::TurnEnd, "").role(COORDINATOR).parent(turn).with(json!({"tokens": {"new": 0, "cached": 0, "out": out}})));
        if agent == "codex" { write(&s, db::Entry::new(Kind::Answer, "It is there.").role(COORDINATOR).parent(turn).with(json!({"open": []}))); }
    }
    db::set_state(&s.runner.conn, &s.sid, db::State::Idle).unwrap();
    let view = crate::crew::view::View::open(&s.runner, &s.sid).unwrap();
    let turn = view.turns.last().unwrap();
    assert_eq!(view.used(turn).into_iter().map(|(name, tokens)| (name, tokens.out)).collect::<Vec<_>>(), [("Claude".to_owned(), 1_000), ("Codex".to_owned(), 3_000)]);
    let story = view.story(view.turns.len() - 1).unwrap();
    assert_eq!(story.parts.iter().map(|part| (part.agent, part.what.as_str(), part.tokens.out)).collect::<Vec<_>>(),
        [(Some(AgentKind::Claude), "1 command", 1_000), (Some(AgentKind::Codex), "1 command", 3_000)]);
}

#[test]
fn a_session_shows_that_it_was_a_crew_and_solo() {
    let mut s = solo();
    let write = |s: &Solo, entry: db::Entry| db::event(&s.runner.conn, &s.sid, entry).unwrap();
    let turn = |s: &Solo, text: &str, answer: &str| {
        let takes = write(s, db::Entry::new(Kind::User, text));
        let turn = write(s, db::Entry::new(Kind::Turn, text).role(COORDINATOR).with(json!({"takes": takes, "agent": "claude"})));
        write(s, db::Entry::new(Kind::Command, "cargo build").role(COORDINATOR).parent(turn).with(json!({"exit": 0})));
        write(s, db::Entry::new(Kind::TurnEnd, "").role(COORDINATOR).parent(turn).with(json!({"tokens": {"new": 0, "cached": 0, "out": 10}})));
        write(s, db::Entry::new(Kind::Answer, answer).role(COORDINATOR).parent(turn).with(json!({"open": []})));
    };
    let letters = |s: &mut Solo| {
        s.f.app.poll_running();
        s.f.app.lives_in(&s.sid, false).iter().map(|span| span.content.to_string()).collect::<String>().trim().to_owned()
    };
    assert_eq!(letters(&mut s), "S");
    s.runner.conn.execute("UPDATE crews SET name='default',def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&CrewDef::built_in()).unwrap(), &s.sid]).unwrap();
    assert_eq!(letters(&mut s), "W");
    turn(&s, "one", "The first is done.");
    write(&s, db::Entry::new(Kind::Notice, "From here on this is Solo: Claude opus high does the work, and Codex and Agy can help."));
    let mut def = CrewDef::solo(&s.f.app.ctx.cfg).unwrap();
    let lead = def.roles.get_mut(COORDINATOR).unwrap();
    (lead.model, lead.effort) = ("opus".into(), "high".into());
    s.runner.conn.execute("UPDATE crews SET name='solo',def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&def).unwrap(), &s.sid]).unwrap();
    turn(&s, "two", "The second is done.");
    db::set_state(&s.runner.conn, &s.sid, db::State::Idle).unwrap();
    assert_eq!(letters(&mut s), "W→S", "it keeps both");
    let sid = s.sid.clone();
    s.f.app.show_crew(&sid, false);
    for (w, h) in [(120, 40), (50, 40)] {
        let out = s.see(w, h);
        let at = |text: &str| out.find(text).unwrap_or_else(|| panic!("{w}: no {text}: {out}"));
        assert!(at("The first is done.") < at("Now Solo ─") && at("Now Solo ─") < at("Claude opus high does the work") && at("does the work") < at("The second is done."), "{w}: {out}");
        assert!(out.lines().next().unwrap().contains("solo · Claude"), "{out}");
        assert!(!out.contains("From here on"), "{out}");
    }
    assert!(s.see(120, 40).lines().next().unwrap().contains("solo · Claude opus high · auto"));
    // Where there is no room for all of it the agent stays.
    let top = s.see(34, 20).lines().next().unwrap().to_owned();
    assert!(top.contains("Claude") && top.contains("auto") && !top.contains("high"), "{top}");
}

#[test]
fn a_dialog_that_is_out_of_date_sends_nothing() {
    let (mut f, sid, _) = solo_session();
    f.app.open_dialog(Some(&sid));
    type_str(&mut f.app, "go on");
    // Another window makes it a crew.
    let store = Store::open(&f.app.ctx.paths.db).unwrap();
    store.conn.execute("UPDATE crews SET name='default',def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&CrewDef::built_in()).unwrap(), &sid]).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("changed meanwhile") && out.contains("Crew•") && out.contains("go on"), "{out}");
    assert!(db::take(&store.conn, &sid).unwrap().is_none());
}

#[test]
fn a_message_never_goes_to_the_window_of_another_session() {
    let mut s = solo();
    let other = { let paths = s.f.app.ctx.paths.clone(); let folder = s.f.dir.path().to_path_buf();
        Runner::create(Store::open(&paths.db).unwrap(), &paths, CrewDef::built_in(), "default", None, &folder).unwrap().session().to_string() };
    crews_off(&mut s.f);
    s.f.app.tell_crew(other.clone(), Command::Message("for the crew".into()));
    s.told_nothing();
    let end = Instant::now() + Duration::from_secs(10);
    while s.f.app.crew_calls.under_way > 0 { assert!(Instant::now() < end); std::thread::sleep(Duration::from_millis(5)); s.f.app.tick_crew(); }
    s.told_nothing();
    assert!(db::take(&s.runner.conn, &other).unwrap().is_none(), "crews are off");
    assert!(s.f.app.msg.as_ref().unwrap().text.contains("not sent"), "{}", s.said());
}

#[test]
fn settings_solo_keeps_what_the_user_did_not_change() {
    let mut f = fx();
    catalogs(&mut f.app);
    let paths = f.app.ctx.paths.clone();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    let file = paths.config_dir.join("config.toml");
    let text = "[frag]\nagents = [\"codex\", \"agy\"]\n[solo]\nagent = \"claude\"\nmodel = \"opus\" # mine\neffort = \"high\"\n";
    std::fs::write(&file, text).unwrap();
    let was = CrewDef::solo(&Config::load(&paths).unwrap()).unwrap();
    assert_eq!(agents(&was)[0], AgentKind::Codex, "Claude is turned off");
    crate::config::save_solo(&paths, &was.clone().solo_with("agy", RoleDef { model: "gemini".into(), ..was.roles["agy"].clone() }), &was).unwrap();
    let now = std::fs::read_to_string(&file).unwrap();
    assert!(now.contains("agent = \"claude\"\nmodel = \"opus\" # mine\neffort = \"high\"") && now.contains("[solo.helpers.agy]\nmodel = \"gemini\""), "{now}");
    // The one that stands in keeps its own model, and Claude keeps what it had also when another one is chosen to lead.
    let was = CrewDef::solo(&Config::load(&paths).unwrap()).unwrap();
    let lead = |agent, model: &str| RoleDef { agent, model: model.into(), ..was.roles[COORDINATOR].clone() };
    crate::config::save_solo(&paths, &was.clone().solo_with(COORDINATOR, lead(AgentKind::Codex, "gpt-6")), &was).unwrap();
    let now = std::fs::read_to_string(&file).unwrap();
    assert!(now.contains("agent = \"claude\"\nmodel = \"opus\" # mine\neffort = \"high\"") && now.contains("[solo.helpers.codex]\nmodel = \"gpt-6\""), "{now}");
    let was = CrewDef::solo(&Config::load(&paths).unwrap()).unwrap();
    assert_eq!(was.roles[COORDINATOR].model, "gpt-6");
    crate::config::save_solo(&paths, &was.clone().solo_with(COORDINATOR, lead(AgentKind::Agy, "gemini")), &was).unwrap();
    let now = std::fs::read_to_string(&file).unwrap();
    assert!(now.contains("agent = \"agy\"\nmodel = \"gemini\"") && now.contains("[solo.helpers.claude]\nmodel = \"opus\"\neffort = \"high\""), "{now}");
    // The only one leads and helps, each with its own model.
    std::fs::write(&file, "[frag]\nagents = [\"codex\"]\n[solo]\nmodel = \"opus\"\n").unwrap();
    for (name, model) in [(COORDINATOR, "gpt-6"), ("codex", "gpt-5")] {
        let was = CrewDef::solo(&Config::load(&paths).unwrap()).unwrap();
        crate::config::save_solo(&paths, &was.clone().solo_with(name, RoleDef { model: model.into(), ..was.roles[name].clone() }), &was).unwrap();
    }
    let both = CrewDef::solo(&Config::load(&paths).unwrap()).unwrap();
    assert_eq!((both.roles[COORDINATOR].model.as_str(), both.roles["codex"].model.as_str()), ("gpt-6", "gpt-5"));
    assert!(std::fs::read_to_string(&file).unwrap().contains("[solo.helpers.claude]\nmodel = \"opus\""));
    std::fs::write(&file, text).unwrap();
    // Bypass was asked for a mode that is not the one of the file any more.
    f.app.ctx.cfg = Config::load(&paths).unwrap();
    solo_settings(&mut f.app);
    select_row(&mut f.app, "Mode");
    for _ in 0..5 {
        if render(&mut f.app, 120, 30).contains("Solo: Bypass never asks") { break; }
        f.app.on_key(ch('m'));
    }
    let text = std::fs::read_to_string(&file).unwrap();
    let text = if text.contains("mode = ") { text.lines().map(|line| if line.starts_with("mode = ") { "mode = \"edits\"" } else { line }).collect::<Vec<_>>().join("\n") }
        else { text.replace("[solo]\n", "[solo]\nmode = \"edits\"\n") };
    std::fs::write(&file, &text).unwrap();
    f.app.on_key(ch('y'));
    assert_eq!(CrewDef::solo(&Config::load(&paths).unwrap()).unwrap().mode, Mode::Edits, "{}", render(&mut f.app, 120, 30));
}

#[test]
fn another_agent_keeps_its_model_when_it_comes_to_the_first_place() {
    let mut s = solo();
    let mut def = db::definition(&s.runner.conn, &s.sid).unwrap();
    (def.roles.get_mut("codex").unwrap().model, def.roles.get_mut("codex").unwrap().effort) = ("gpt-6".into(), "high".into());
    s.runner.conn.execute("UPDATE crews SET def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&def).unwrap(), &s.sid]).unwrap();
    let sid = s.sid.clone();
    s.f.app.show_crew(&sid, false);
    s.types("/agent");
    s.key(KeyCode::Left);
    s.key(KeyCode::Down);
    s.key(KeyCode::Enter);
    assert_eq!(s.set(), set(COORDINATOR, AgentKind::Codex, "gpt-6", "high"));
}

#[test]
fn a_form_of_solo_changes_nothing_in_a_crew() {
    let mut s = solo();
    s.types("/agent");
    s.key(KeyCode::Down);
    s.key(KeyCode::Enter);
    // Another window made a crew of it.
    s.runner.conn.execute("UPDATE crews SET name='default',def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&CrewDef::built_in()).unwrap(), &s.sid]).unwrap();
    s.see(120, 30);
    s.key(KeyCode::Enter);
    assert!(s.said().contains("changed meanwhile"), "{}", s.said());
    s.told_nothing();
}

#[test]
fn the_value_of_solo_chooses_nothing_in_a_crew() {
    let mut s = solo();
    s.types("/agent");
    s.key(KeyCode::Left);
    s.runner.conn.execute("UPDATE crews SET name='default',def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&CrewDef::built_in()).unwrap(), &s.sid]).unwrap();
    s.see(120, 30);
    s.key(KeyCode::Down);
    s.key(KeyCode::Enter);
    assert!(s.see(120, 30).contains("Executor · model"));
    s.told_nothing();
}

#[test]
fn a_form_does_not_bring_back_the_agent_that_led() {
    let mut s = solo();
    s.types("/agent");
    s.key(KeyCode::Enter);
    let def = db::definition(&s.runner.conn, &s.sid).unwrap().led_by(AgentKind::Codex);
    s.runner.conn.execute("UPDATE crews SET def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&def).unwrap(), &s.sid]).unwrap();
    s.see(120, 30);
    s.key(KeyCode::Enter);
    assert!(s.said().contains("changed meanwhile"), "{}", s.said());
    s.told_nothing();
}

#[test]
fn a_pasted_model_gets_its_list_too() {
    let mut s = solo();
    if let Screen::Crew(window) = &mut s.f.app.screen { window.input.set("/model codex gpt-6"); }
    s.key(KeyCode::Enter);
    let end = Instant::now() + Duration::from_secs(10);
    while s.said() != "Codex: gpt-6" {
        assert!(Instant::now() < end, "{}", s.said());
        s.f.app.tick_live(crate::model::now_ms());
        s.f.app.tick_crew();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(s.set(), set("codex", AgentKind::Codex, "gpt-6", ""));
}

#[test]
fn a_message_for_one_agent_does_not_go_to_another() {
    let (mut f, sid, _) = solo_session();
    f.app.open_dialog(Some(&sid));
    type_str(&mut f.app, "go on");
    let store = Store::open(&f.app.ctx.paths.db).unwrap();
    let def = db::definition(&store.conn, &sid).unwrap().led_by(AgentKind::Codex);
    store.conn.execute("UPDATE crews SET def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&def).unwrap(), &sid]).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("changed meanwhile") && out.contains("continue · Codex") && out.contains("go on"), "{out}");
    assert!(db::take(&store.conn, &sid).unwrap().is_none());
}
