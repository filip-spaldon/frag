//! The console's agent, model and effort choices against the live catalogs (fake fetcher).

use super::*;
use crate::crew::{config::RoleConfig, db, model::Role};
use crate::live::{State, tests::Fake};

struct Crew {
    fx: Fx,
    fake: std::sync::Arc<Fake>,
    sid: String,
}

impl Crew {
    /// Every role has a model its agent offers; the console is open and the catalogs still load.
    fn new() -> anyhow::Result<Self> {
        let mut fx = fx();
        let (sid, _) = crew_fixture(&mut fx, "Live fixture")?;
        let fake = crew_catalog_fixture(&mut fx);
        Ok(Self { fx, fake, sid })
    }

    fn open(mut self) -> Self {
        self.fx.app.reload();
        self.key(code(KeyCode::Enter));
        assert!(matches!(self.fx.app.screen, Screen::Console(_)));
        self
    }

    fn ready() -> anyhow::Result<Self> {
        let mut crew = Self::new()?.open();
        settle_catalogs(&mut crew.fx.app);
        Ok(crew)
    }

    fn key(&mut self, key: KeyEvent) { self.fx.app.on_key(key); }

    fn roles_tab(&mut self, role: Role) {
        self.key(code(KeyCode::Tab));
        self.key(ch('4'));
        for _ in 0..Role::ALL.iter().position(|r| *r == role).unwrap() { self.key(code(KeyCode::Down)); }
    }

    fn command(&mut self, text: &str) {
        self.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        type_str(&mut self.fx.app, text);
        self.key(code(KeyCode::Enter));
    }

    fn out(&mut self) -> String { render(&mut self.fx.app, 160, 40) }

    fn assert_filter(&mut self, value: &str) {
        let mut frame = render_terminal(&mut self.fx.app, 160, 40);
        assert!(frame.backend().cursor_visible());
        let cursor = frame.get_cursor_position().unwrap();
        let label = format!("Filter › {value}");
        let start = usize::from(cursor.x).checked_sub(label.chars().count()).unwrap();
        let actual: String = (start as u16..cursor.x)
            .map(|column| frame.backend().buffer()[(column, cursor.y)].symbol()).collect();
        assert_eq!(actual, label);
    }

    fn message(&self) -> String { self.fx.app.msg.as_ref().map(|msg| msg.text.clone()).unwrap_or_default() }

    /// The specs sent to the engine, oldest first.
    fn sent(&self) -> Vec<(Role, Option<RoleConfig>)> {
        let mut rows = self.fx.app.ctx.store.conn.prepare("SELECT payload_json FROM crew_inbox WHERE session_id=?1 ORDER BY id").unwrap();
        rows.query_map([&self.sid], |row| row.get::<_, String>(0)).unwrap().filter_map(|text| {
            let value = serde_json::from_str::<serde_json::Value>(&text.unwrap()).unwrap()["args"].take();
            let role = value.get("role")?.as_str()?.parse().ok()?;
            Some((role, serde_json::from_value(value.get("spec")?.clone()).unwrap()))
        }).collect()
    }

    fn last(&self) -> (Role, String, String, String) {
        let (role, spec) = self.sent().pop().unwrap_or_else(|| panic!("nothing sent: {}", self.message()));
        let spec = spec.unwrap();
        (role, spec.agent.to_string(), spec.model, spec.effort)
    }

    fn wait_applied(&mut self, role: Role, want: impl Fn(&RoleConfig) -> bool) {
        let (conn, sid) = (&self.fx.app.ctx.store.conn, &self.sid);
        wait_until("role change", || db::crew(conn, sid).unwrap().roles[&role].as_ref().is_some_and(&want));
    }

    fn set_limits(&self, limits: serde_json::Value) {
        self.fx.app.ctx.store.conn.execute("UPDATE crews SET status='paused',runtime_json=json_set(runtime_json,'$.status','paused',
            '$.limit_pause',json('true'),'$.limits',json(?2)) WHERE session_id=?1", rusqlite::params![self.sid, limits.to_string()]).unwrap();
    }

    fn tick(&mut self) { self.fx.app.tick_live(crate::model::now_ms()); }
}

fn spec(role: Role, agent: &str, model: &str, effort: &str) -> (Role, String, String, String) {
    (role, agent.into(), model.into(), effort.into())
}

#[test]
fn keys_choose_agent_model_and_effort_from_the_live_lists() -> anyhow::Result<()> {
    let mut crew = Crew::ready()?;
    crew.roles_tab(Role::Tester);
    crew.key(ch('a'));
    let out = crew.out();
    println!("AGENT\n{out}");
    for text in ["─ Agent for Tester ", "a different vendor than the Executor", "claude-sonnet-5-5 · medium   5h 31%  7d 10% · now",
        "gpt-fixture · medium         5h 64%  7d 10% · now   same vendor as the Executor", "gemini-fixture · high        5h 12%  7d 10% · now",
        "↑↓ Choose", "enter Apply", "esc Cancel"] {
        assert!(out.contains(text), "{text}\n{out}");
    }
    crew.key(code(KeyCode::Down));
    crew.key(code(KeyCode::Down));
    crew.key(code(KeyCode::Enter));
    assert_eq!(crew.last(), spec(Role::Tester, "agy", "gemini-fixture", "high"));
    crew.fx.app.shutdown();

    let mut crew = Crew::ready()?;
    crew.roles_tab(Role::Planner);
    crew.key(ch('m'));
    let out = crew.out();
    println!("MODEL\n{out}");
    assert!(out.contains("─ Model for Planner · Claude ") && out.contains("effort follows the model"), "{out}");
    assert!(out.contains("claude-sonnet-5-5 · medium   default") && out.contains("a good reviewer") && out.contains("▌ claude-opus-5-5 · high"), "{out}");
    type_str(&mut crew.fx.app, "haiku");
    crew.assert_filter("haiku");
    crew.key(code(KeyCode::Enter));
    assert!(crew.out().contains("Effort for Planner · Claude"));
    assert!(crew.sent().is_empty());
    crew.key(code(KeyCode::Enter));
    assert_eq!(crew.last(), spec(Role::Planner, "claude", "haiku", "low"));
    crew.fx.app.shutdown();

    let mut crew = Crew::ready()?;
    crew.roles_tab(Role::Executor);
    crew.key(ch('e'));
    assert!(crew.out().contains("─ Effort for Executor · Codex "));
    crew.key(code(KeyCode::Up));
    crew.key(code(KeyCode::Enter));
    // The empty stored model is sent by name once the catalog tells it.
    assert_eq!(crew.last(), spec(Role::Executor, "codex", "gpt-fixture", "low"));
    crew.fx.app.shutdown();
    Ok(())
}

#[test]
fn sidebar_keys_and_esc_keep_the_role_and_send_nothing() -> anyhow::Result<()> {
    let mut crew = Crew::ready()?;
    crew.key(code(KeyCode::Tab));
    crew.key(ch('r'));
    for (key, title) in [('a', "Agent for Planner"), ('m', "Model for Planner · Claude"), ('e', "Effort for Planner · Claude")] {
        crew.key(ch(key));
        assert!(crew.out().contains(title), "{title}");
        crew.key(code(KeyCode::Esc));
        assert!(!crew.out().contains(title) && matches!(crew.fx.app.screen, Screen::Console(_)));
    }
    // Choosing the agent the role has changes nothing.
    crew.key(ch('a'));
    crew.key(code(KeyCode::Enter));
    assert!(crew.sent().is_empty());
    Ok(())
}

#[test]
fn slash_commands_filter_the_live_picker_for_models_and_efforts() -> anyhow::Result<()> {
    for (command, want) in [
        ("/agent @reviewer claude", spec(Role::Reviewer, "claude", "sonnet", "medium")),
        ("/model @planner claude-haiku-5-5", spec(Role::Planner, "claude", "haiku", "low")),
        ("/effort @planner max", spec(Role::Planner, "claude", "opus", "max")),
    ] {
        let mut crew = Crew::ready()?;
        crew.command(command);
        assert!(crew.sent().is_empty(), "{command}");
        let title = if command.starts_with("/agent") { "Agent for Reviewer" }
            else if command.starts_with("/model") { "Model for Planner" } else { "Effort for Planner" };
        assert!(crew.out().contains(title));
        crew.key(code(KeyCode::Enter));
        if command.starts_with("/model") {
            assert!(crew.out().contains("Effort for Planner") && crew.sent().is_empty());
            crew.key(code(KeyCode::Enter));
        }
        assert_eq!(crew.last(), want, "{command}");
        crew.fx.app.shutdown();
    }
    let mut crew = Crew::ready()?;
    for (command, title, notice) in [
        ("/agent @planner gpt", "Agent for Planner", "gpt is not an enabled agent"),
        ("/model @planner opus-9", "Model for Planner · Claude", "opus-9 is not offered by Claude"),
        ("/effort @planner low", "Effort for Planner · Claude", "low is not an effort of claude-opus-5-5"),
    ] {
        crew.command(command);
        let out = crew.out();
        let value = command.rsplit(' ').next().unwrap();
        assert!(out.contains(title) && out.contains(notice) && out.contains("No matches"), "{out}");
        crew.assert_filter(value);
        let Screen::Console(console) = &crew.fx.app.screen else { panic!("console") };
        assert!(console.draft().is_empty());
        crew.key(code(KeyCode::Esc));
    }
    for (command, title) in [("/agent @tester", "Agent for Tester"), ("/model @tester", "Model for Tester · Claude"), ("/effort @tester", "Effort for Tester · Claude")] {
        crew.command(command);
        assert!(crew.out().contains(title), "{command}");
        crew.key(code(KeyCode::Esc));
    }
    assert!(crew.sent().is_empty());
    // The refused value is the filter: correcting it chooses the model.
    crew.command("/model @planner haiku-9");
    for _ in 0..2 { crew.key(code(KeyCode::Backspace)); }
    assert!(!crew.out().contains("is not offered"));
    crew.key(code(KeyCode::Enter));
    crew.key(code(KeyCode::Enter));
    assert_eq!(crew.last(), spec(Role::Planner, "claude", "haiku", "low"));
    crew.fx.app.shutdown();
    Ok(())
}

#[test]
fn a_change_waits_for_the_catalog_and_applies_or_is_cancelled() -> anyhow::Result<()> {
    let crew = Crew::new()?;
    let fake = crew.fake.clone();
    let gate = fake.gate.lock().unwrap();
    let mut crew = crew.open();
    crew.tick();
    crew.command("/agent @planner codex");
    assert!(crew.sent().is_empty());
    crew.key(code(KeyCode::Enter));
    for (w, h) in [(160, 40), (160, 8), (60, 16), (50, 30)] {
        let out = render(&mut crew.fx.app, w, h);
        assert!(out.contains("asking Codex…") && out.contains("esc Cancel"), "{w}x{h}\n{out}");
    }
    crew.key(code(KeyCode::Esc));
    assert!(!crew.out().contains("asking Codex…"));
    crew.command("/agent @reviewer codex");
    assert!(crew.sent().is_empty());
    crew.key(code(KeyCode::Enter));
    crew.tick();
    assert!(crew.sent().is_empty());
    drop(gate);
    settle_catalogs(&mut crew.fx.app);
    assert_eq!(crew.sent().len(), 1, "the cancelled change must not come back");
    assert_eq!(crew.last(), spec(Role::Reviewer, "codex", "gpt-fixture", "medium"));
    crew.fx.app.shutdown();
    Ok(())
}

#[test]
fn a_catalog_that_arrives_fills_the_open_picker() -> anyhow::Result<()> {
    let crew = Crew::new()?;
    let fake = crew.fake.clone();
    let gate = fake.gate.lock().unwrap();
    let mut crew = crew.open();
    crew.tick();
    crew.command("/model @planner");
    for (w, h) in [(160, 40), (160, 8), (60, 16), (50, 30)] {
        let out = render(&mut crew.fx.app, w, h);
        assert!(out.contains("Model for Planner") && out.contains("asking Claude…"), "{w}x{h}\n{out}");
    }
    // Stored names show while the catalogs load.
    assert!(crew.out().contains("CL opus · high"));
    drop(gate);
    settle_catalogs(&mut crew.fx.app);
    let out = crew.out();
    assert!(out.contains("▌ claude-opus-5-5 · high") && !out.contains("asking Claude…"), "{out}");
    assert!(out.contains("CL claude-opus-5-5 · high") && out.contains("CL claude-haiku-5-5 · low"), "{out}");
    Ok(())
}

#[test]
fn without_a_catalog_the_role_stays_unchanged_and_the_picker_retries() -> anyhow::Result<()> {
    let crew = Crew::new()?;
    *crew.fake.models.lock().unwrap() = Some("login expired".into());
    let mut crew = crew.open();
    settle_catalogs(&mut crew.fx.app);
    crew.command("/model @planner");
    let out = crew.out();
    assert!(out.contains("unavailable · login expired") && out.contains("r Retry"), "{out}");
    *crew.fake.models.lock().unwrap() = None;
    crew.key(ch('r'));
    wait_until("retried catalog", || { crew.tick(); matches!(crew.fx.app.live.models(AgentKind::Claude), State::Ready(..)) });
    assert!(crew.out().contains("▌ claude-opus-5-5 · high"));

    let crew = Crew::new()?;
    *crew.fake.models.lock().unwrap() = Some("login expired".into());
    let mut crew = crew.open();
    settle_catalogs(&mut crew.fx.app);
    crew.command("/model @planner --danger");
    assert!(crew.out().contains("unavailable · login expired"));
    crew.key(code(KeyCode::Enter));
    assert!(crew.sent().is_empty());
    crew.key(code(KeyCode::Esc));
    crew.command("/model @planner my-model");
    crew.key(code(KeyCode::Enter));
    crew.assert_filter("my-model");
    assert!(crew.sent().is_empty());
    crew.key(code(KeyCode::Esc));
    // A saved label is not a model name.
    crew.fx.app.ctx.cfg.agents.agy.default_model = "Agy Model (High)".into();
    crew.tick();
    crew.command("/agent @tester agy");
    assert!(crew.sent().is_empty());
    crew.key(code(KeyCode::Enter));
    let out = crew.out();
    assert!(out.contains("Model for Tester · Agy") && out.contains("unavailable · login expired") && out.contains("r Retry"), "{out}");
    crew.key(code(KeyCode::Enter));
    assert!(crew.sent().is_empty());
    crew.fx.app.shutdown();
    Ok(())
}

#[test]
fn rate_limit_card_moves_the_role_to_another_agent_through_the_engine() -> anyhow::Result<()> {
    let crew = Crew::new()?;
    let reset = crate::model::now_ms() + 3 * 3_600_000;
    crew.set_limits(serde_json::json!({"reviewer": reset}));
    let mut crew = crew.open();
    settle_catalogs(&mut crew.fx.app);
    crew.key(ch('3'));
    let limit = format!("rate limited until {}", crate::crew::engine::clock_text(reset));
    for (w, h) in [(160, 40), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut crew.fx.app, w, h);
        // The limited agent is not the first choice.
        assert!(out.contains("Agent for Reviewer") && out.contains("▌ Claude") && out.contains(&limit), "{w}x{h}\n{out}");
        // Both windows and their age come before the long form of the vendor hint.
        assert!(out.contains("5h 31%  7d 10% · now"), "{w}x{h}\n{out}");
        assert!(out.contains(match w {
            50 => "Codex     5h 64% · now  Executor’s vendor ",
            60 => "Codex     5h 64%  7d 10% · now  Executor’s vendor ",
            _ => "5h 64%  7d 10% · now   same vendor as the Executor ",
        }), "{w}x{h}\n{out}");
    }
    let out = render(&mut crew.fx.app, 160, 8);
    assert!(out.contains("Agent for Reviewer") && out.contains("▌ Claude"), "{out}");
    crew.key(code(KeyCode::Enter));
    crew.wait_applied(Role::Reviewer, |spec| spec.agent == AgentKind::Claude && spec.model == "sonnet" && spec.effort == "medium");
    crew.fx.app.shutdown();

    let crew = Crew::new()?;
    crew.set_limits(serde_json::json!({"planner": null}));
    let mut crew = crew.open();
    settle_catalogs(&mut crew.fx.app);
    crew.key(ch('3'));
    assert!(crew.out().contains("rate limited · reset time unknown"));
    crew.key(code(KeyCode::Esc));
    crew.key(ch('2'));
    type_str(&mut crew.fx.app, "sonnet");
    crew.key(code(KeyCode::Enter));
    crew.key(code(KeyCode::Enter));
    crew.wait_applied(Role::Planner, |spec| spec.model == "sonnet" && spec.effort == "medium");
    crew.fx.app.shutdown();
    Ok(())
}

#[test]
fn turning_a_role_on_uses_the_preset_or_the_live_default() -> anyhow::Result<()> {
    for (offered, want) in [(true, "opus"), (false, "sonnet")] {
        let crew = Crew::new()?;
        if !offered { crew.fake.catalogs.lock().unwrap().get_mut(&AgentKind::Claude).unwrap().retain(|model| model.id != "opus"); }
        let conn = &crew.fx.app.ctx.store.conn;
        let mut roles = db::crew(conn, &crew.sid)?.roles;
        roles.insert(Role::Planner, None);
        conn.execute("UPDATE crews SET roles_json=?2 WHERE session_id=?1", rusqlite::params![crew.sid, serde_json::to_string(&roles)?])?;
        let mut crew = crew.open();
        settle_catalogs(&mut crew.fx.app);
        crew.roles_tab(Role::Planner);
        crew.key(ch('o'));
        let (role, agent, model, _) = crew.last();
        assert_eq!((role, agent.as_str(), model.as_str()), (Role::Planner, "claude", want));
        crew.fx.app.shutdown();
    }
    Ok(())
}

#[test]
fn a_model_no_longer_offered_is_marked_and_chat_headers_use_the_live_name() -> anyhow::Result<()> {
    let crew = Crew::new()?;
    crew.fake.catalogs.lock().unwrap().get_mut(&AgentKind::Claude).unwrap().retain(|model| model.id != "opus");
    let turn = db::event(&crew.fx.app.ctx.store.conn, &crew.sid, db::EventInput { kind: "turn", role: Some(Role::Coordinator), task: None,
        parent: None, text: "Go", payload: serde_json::json!({"agent":"claude","model":"haiku","effort":"low"}) })?;
    db::event(&crew.fx.app.ctx.store.conn, &crew.sid, db::EventInput { kind: "message", role: Some(Role::Coordinator), task: None,
        parent: Some(turn), text: "On it", payload: serde_json::Value::Null })?;
    let mut crew = crew.open();
    assert!(crew.out().contains("Coordinator  haiku · low"));
    settle_catalogs(&mut crew.fx.app);
    let buffer = render_buffer(&mut crew.fx.app, 160, 40);
    let out = buffer_text(&buffer);
    assert!(out.contains("Coordinator  claude-haiku-5-5 · low"), "{out}");
    assert!(out.contains("opus not offered") && styled_text(&buffer, "opus not offered", super::super::theme::warn()), "{out}");
    crew.roles_tab(Role::Planner);
    for (w, h) in [(160, 40), (120, 30), (60, 16), (50, 30), (160, 8)] {
        assert!(roles_page(&mut crew.fx.app, w, h, |out| out.contains("opus not offered")), "{w}x{h}");
    }
    Ok(())
}

#[test]
fn read_only_consoles_open_no_picker() -> anyhow::Result<()> {
    for team in [false, true] {
        let crew = Crew::new()?;
        if team { crew.fx.app.ctx.store.set_session_workspace(&crew.sid, "frag-team", "ro")?; }
        let console = super::super::console::Console::open(&crew.fx.app.ctx, crew.sid.clone(), !team)?;
        let mut crew = crew;
        crew.fx.app.screen = Screen::Console(Box::new(console));
        if team {
            crew.tick();
            assert!(!crew.fake.calls.lock().unwrap().iter().any(|(kind, _)| *kind == "models"), "a team crew shows stored names");
        } else { settle_catalogs(&mut crew.fx.app); }
        crew.command("/model opus");
        crew.key(code(KeyCode::Tab));
        for tab in ['1', '4'] {
            crew.key(ch(tab));
            for key in ['a', 'm', 'e', 'o'] {
                crew.key(ch(key));
                let out = crew.out();
                assert!(!out.contains(" for Coordinator") && out.contains("read-only"), "{key}\n{out}");
            }
        }
        assert!(crew.sent().is_empty());
    }
    Ok(())
}

#[test]
fn narrow_picker_details_reveal_vendor_advice_and_long_model_descriptions() -> anyhow::Result<()> {
    let crew = Crew::new()?;
    crew.fake.catalogs.lock().unwrap().get_mut(&AgentKind::Claude).unwrap()[0].description =
        format!("{}now visible at the end", "long model description ".repeat(20));
    let mut crew = crew.open();
    settle_catalogs(&mut crew.fx.app);
    crew.command("/agent @tester codex");
    let out = render(&mut crew.fx.app, 50, 8);
    assert!(out.contains("F2 Details"));
    crew.key(code(KeyCode::F(2)));
    for _ in 0..5 {
        render(&mut crew.fx.app, 50, 8);
        crew.key(code(KeyCode::Down));
    }
    assert!(render(&mut crew.fx.app, 50, 8).contains("independent check"));
    crew.key(code(KeyCode::Esc));
    crew.command("/model @tester sonnet");
    assert!(!render(&mut crew.fx.app, 50, 8).contains("now visible at the end"));
    crew.key(code(KeyCode::F(2)));
    for _ in 0..20 {
        render(&mut crew.fx.app, 50, 8);
        crew.key(code(KeyCode::Down));
    }
    assert!(render(&mut crew.fx.app, 50, 8).contains("now visible at the end"));
    assert!(crew.sent().is_empty());
    Ok(())
}

#[test]
fn pickers_fit_every_size() -> anyhow::Result<()> {
    let mut crew = Crew::ready()?;
    for command in ["/agent @tester", "/model @tester", "/model @tester nothing-like-this", "/effort @tester"] {
        crew.command(command);
        for (w, h) in (1..=200).step_by(3).map(|w| (w, 16)).chain((1..=60).map(|h| (50, h))).chain([(1, 1), (160, 8), (200, 60)]) {
            render(&mut crew.fx.app, w, h);
        }
        for (w, h) in [(160, 8), (60, 16), (50, 30)] {
            let out = render(&mut crew.fx.app, w, h);
            assert!(out.contains(" for Tester") && out.contains("esc Cancel"), "{w}x{h}\n{out}");
            assert!(out.contains('▌') || out.contains("nothing-like-this"), "{w}x{h}\n{out}");
        }
        crew.key(code(KeyCode::Esc));
    }
    Ok(())
}
