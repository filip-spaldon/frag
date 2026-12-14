use super::*;
use crate::{config::{Config, Paths}, crew::{config::CrewConfig, db::{self, EventInput},
    driver::mock::Script, engine::{Engine, NewCrew}, model::{Changes, TaskInput}}, store::Store};
use crossterm::event::{KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
use serde_json::json;

struct Fixture {
    _dir: tempfile::TempDir,
    ctx: Ctx,
    console: Console,
    ts: i64,
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::with_home(dir.path());
        paths.ensure()?;
        let cfg = CrewConfig { changes: Changes::Off, fresh_context_pct: 75, ..CrewConfig::default() };
        let mut roles = cfg.preset("default")?;
        for (role, agent, model, effort) in [
            (Role::Coordinator, AgentKind::Claude, "claude-haiku-5-5", "low"),
            (Role::Planner, AgentKind::Claude, "claude-new", "low"),
            (Role::Executor, AgentKind::Codex, "gpt-6.2-sol", "medium"),
            (Role::Reviewer, AgentKind::Agy, "gemini-4-hydrogen", "high"),
        ] {
            let spec = roles.get_mut(&role).unwrap().as_mut().unwrap();
            spec.agent = agent;
            spec.model = model.into();
            spec.effort = effort.into();
        }
        roles.insert(Role::Tester, None);
        let engine = Engine::create_with_roles(Store::open(&paths.db)?, paths.clone(), cfg, Script::default(),
            NewCrew { title: "Crew tabs", folder: dir.path(), goal: "Complete the fixture",
                preset: "default", extra: &[], bypass_confirmation: None }, roles)?;
        let sid = engine.id().to_owned();
        let store = Store::open(&paths.db)?;
        let conn = &store.conn;
        let ts = 1_800_000_000_000i64;
        db::add_tasks(conn, &sid, &[
            TaskInput { title: "Add crew list".into(), details_md: "**Show** `crew ls` and the session state.".into(),
                verify_md: "cargo build --offline".into() },
            TaskInput { title: "Test crew list".into(), details_md: "- Check an empty store.\n- Check a populated store.".into(),
                verify_md: "cargo test --offline --quiet".into() },
            TaskInput { title: "Document crew list".into(), details_md: "Add an example.".into(),
                verify_md: "Read the help text.".into() },
        ])?;
        conn.execute("UPDATE crew_tasks SET tries=1,status='accepted',test_json=?2,review_json=?3,diff_stat=?4
            WHERE session_id=?1 AND ord=1", rusqlite::params![sid, r#"{"result":"pass"}"#,
                r#"{"verdict":"accept"}"#, json!({"files":["cli.rs"],"stat":"1 file changed, 60 insertions(+), 3 deletions(-)"}).to_string()])?;
        conn.execute("UPDATE crew_tasks SET tries=2,status='reviewing' WHERE session_id=?1 AND ord=2", [&sid])?;
        let task = db::tasks(conn, &sid)?[1].id;
        let event = |kind, role, task, parent, text, payload| {
            db::event(conn, &sid, EventInput { kind, role: Some(role), task, parent, text, payload })
        };
        let planner = event("turn", Role::Planner, None, None, "Plan the work",
            json!({"agent":"claude","model":"claude-opus-5-5","effort":"high"}))?;
        let plan = event("plan", Role::Planner, None, Some(planner), "Plan submitted", json!({"first":1,"last":3}))?;
        conn.execute("UPDATE crew_events SET ts=?2 WHERE id=?1", (plan, ts))?;
        let reviewer = event("turn", Role::Reviewer, Some(task), None, "Review task 2",
            json!({"agent":"agy","try":2}))?;
        event("message", Role::Reviewer, Some(task), Some(reviewer), "Checked the empty-store message and its test.", Value::Null)?;
        event("paused", Role::Reviewer, Some(task), Some(reviewer), "Agy unavailable while reviewing", Value::Null)?;
        conn.execute("UPDATE crews SET status='paused',runtime_json=json_set(runtime_json,'$.status','paused',
            '$.role_context',json(?2)) WHERE session_id=?1",
            (&sid, r#"{"reviewer":{"input":120,"window":1000}}"#))?;
        conn.execute("UPDATE crew_roles SET tokens_out=97000 WHERE session_id=?1 AND role='executor'", [&sid])?;
        conn.execute("UPDATE crew_roles SET native_id='4c1d77e0-0000-0000-0000-000000000000',tokens_in=13000
            WHERE session_id=?1 AND role='reviewer'", [&sid])?;
        let agents = paths.config_dir.join("agents");
        std::fs::create_dir_all(&agents)?;
        for name in ["Explore", "code-reviewer", "test-runner"] {
            std::fs::write(agents.join(format!("{name}.md")), format!("---\ndescription: {name}\n---\n"))?;
        }
        let ctx = Ctx { paths, cfg: Config::default(), store };
        let mut console = Console::open(&ctx, sid, false)?;
        console.key(&ctx, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))?;
        Ok(Self { _dir: dir, ctx, console, ts })
    }

    fn key(&mut self, key: KeyCode) -> anyhow::Result<()> {
        self.console.key(&self.ctx, KeyEvent::new(key, KeyModifiers::NONE))?;
        Ok(())
    }

    fn reviewer(&mut self) -> anyhow::Result<()> {
        self.key(KeyCode::Char('4'))?;
        for _ in 0..4 { self.key(KeyCode::Down)?; }
        Ok(())
    }

    fn render(&self, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| super::super::draw(frame, &self.console, None, true)).unwrap();
        terminal.backend().buffer().clone()
    }
}

fn text(buffer: &Buffer, x: u16, y: u16, width: u16, height: u16) -> String {
    (y..y + height).map(|row| {
        let line = (x..x + width).map(|col| buffer[(col, row)].symbol()).collect::<String>();
        line.trim_end().to_owned()
    }).collect::<Vec<_>>().join("\n").trim_end().to_owned()
}

fn full(buffer: &Buffer) -> String { text(buffer, 0, 0, buffer.area.width, buffer.area.height) }

fn body(buffer: &Buffer) -> String { text(buffer, 52, 3, 104, 30) }

#[test]
fn plan_at_160x40() -> anyhow::Result<()> {
    let mut fx = Fixture::new()?;
    fx.key(KeyCode::Char('2'))?;
    let buffer = fx.render(160, 40);
    println!("PLAN\n{}", full(&buffer));
    let out = body(&buffer);
    assert_eq!(out, format!(r#"Plan v1  Planner · claude-opus-5-5 · high · {} · 3 tasks

Goal  Complete the fixture

▌ ✓ 1  Add crew list{}+60 −3
   Show crew ls and the session state.
   Verify cargo build --offline
   1 try · Test ✓ passed · Review ✓ accepted

  ◐ 2  Test crew list{}reviewing
   • Check an empty store.
   • Check a populated store.
   Verify cargo test --offline --quiet
   2 tries

  ○ 3  Document crew list{}pending
   Add an example.
   Verify Read the help text."#, plan_time(fx.ts), " ".repeat(78), " ".repeat(74), " ".repeat(72)));
    assert!(buffer[(55, 8)].modifier.contains(ratatui::style::Modifier::BOLD));
    assert_eq!(buffer[(60, 8)].fg, theme::accent().fg.unwrap_or(ratatui::style::Color::Reset));
    Ok(())
}

#[test]
fn roles_at_160x40() -> anyhow::Result<()> {
    let mut fx = Fixture::new()?;
    fx.reviewer()?;
    let buffer = fx.render(160, 40);
    println!("ROLES\n{}", full(&buffer));
    let out = body(&buffer);
    assert_eq!(out, format!(r#"  Role         Agent   Model               Effort  Access       Subagents Context Tokens State
{}
  Coordinator  Claude  claude-haiku-5-5    low     crew tools   —         —       —      idle
  Planner      Claude  claude-new          low     read-only    3 on      —       —      ✓ plan v1
  Executor     Codex   gpt-6.2-sol         medium  write        3 on      —       97k    waiting
  Tester       —       —                   —       —            —         —       —      off
▌ Reviewer     Agy     gemini-4-hydrogen   high    read-only    3 on      12%     13k    waiting

Reviewer
Role session  agy 4c1d77e0 · 1 turn · context 12% · a fresh one at 75%
Prompt        built-in   p Edit
Subagents     Explore ✓   code-reviewer ✓   test-runner ✓   s Change
Last task     task 2, try 2 · Checked the empty-store message and its test.
State         ⏸ paused: Agy unavailable while reviewing

A new agent gets a new role session with the crew card and a digest of the role’s work;
the old role session stays in history. Model and effort apply from the next turn."#, "─".repeat(104)));
    use ratatui::style::Modifier;
    let selected = theme::selected();
    assert!((52..156).all(|x| buffer[(x, 9)].bg == selected.bg.unwrap_or(ratatui::style::Color::Reset)
        && buffer[(x, 9)].modifier.contains(selected.add_modifier)));
    assert!(buffer[(54, 8)].modifier.contains(Modifier::DIM));
    assert_eq!(theme::agent(AgentKind::Agy).fg.unwrap_or(ratatui::style::Color::Reset), buffer[(67, 9)].fg);
    Ok(())
}

#[test]
fn narrow_roles_and_detail_scrolling() -> anyhow::Result<()> {
    let mut fx = Fixture::new()?;
    fx.reviewer()?;
    for (width, height) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = full(&fx.render(width, height));
        assert!(out.contains("▌ Reviewer") && !out.contains("Subagents  Context"), "{width}x{height}\n{out}");
    }
    let out = full(&fx.render(50, 30));
    assert!(out.contains("Role session") && out.contains("agy 4c1d77e0") && out.contains('…'), "{out}");
    fx.render(160, 8);
    let mut details = String::new();
    for _ in 0..10 {
        fx.key(KeyCode::PageDown)?;
        details.push_str(&full(&fx.render(160, 8)));
    }
    assert!(details.contains("Agy unavailable while reviewing") && details.contains("Model and effort"), "{details}");
    Ok(())
}

#[test]
fn empty_and_folded_plan_scroll_with_keys() -> anyhow::Result<()> {
    let mut fx = Fixture::new()?;
    fx.ctx.store.conn.execute("UPDATE crew_tasks SET details_md=?2 WHERE session_id=?1 AND ord=1",
        (&fx.console.sid, "A long description with enough words to fill several narrow lines. ".repeat(12) + "END-OF-DETAILS"))?;
    fx.console.refresh(&fx.ctx)?;
    fx.key(KeyCode::Char('2'))?;
    // Tasks start expanded so the whole plan is immediately readable; PageDown and `]` navigate quickly.
    let mut expanded = full(&fx.render(50, 30));
    assert!(!expanded.contains("enter to expand"), "{expanded}");
    for _ in 0..8 {
        fx.key(KeyCode::PageDown)?;
        expanded.push_str(&full(&fx.render(50, 30)));
    }
    assert!(expanded.contains("END-OF-DETAILS"), "{expanded}");
    fx.key(KeyCode::Home)?;
    fx.render(50, 30);
    // Enter folds the selected task; Enter again expands it.
    fx.key(KeyCode::Enter)?;
    let folded = full(&fx.render(50, 30));
    assert!(folded.contains("folded · enter to expand") && !folded.contains("END-OF-DETAILS"), "{folded}");
    fx.key(KeyCode::Enter)?;
    fx.render(50, 30);
    // `]` jumps directly across task headings.
    fx.key(KeyCode::Char(']'))?;
    fx.render(50, 30);
    fx.key(KeyCode::Char(']'))?;
    let jumped = full(&fx.render(50, 30));
    assert!(jumped.contains("▌ ○ 3"), "{jumped}");
    fx.ctx.store.conn.execute("DELETE FROM crew_events WHERE session_id=?1 AND kind='plan'", [&fx.console.sid])?;
    fx.console.refresh(&fx.ctx)?;
    assert!(full(&fx.render(160, 40)).contains("The Coordinator asks the Planner when the work needs a plan."));
    Ok(())
}

#[test]
fn both_tabs_fit_supported_sizes() -> anyhow::Result<()> {
    let mut fx = Fixture::new()?;
    fx.key(KeyCode::Char('2'))?;
    for tab in ['2', '4'] {
        fx.key(KeyCode::Char(tab))?;
        // Cross each width and height boundary, plus exercise the full ranges independently.
        for (width, height) in (10..=200).map(|w| (w, 16)).chain((1..=60).map(|h| (50, h)))
            .chain([(10, 1), (10, 60), (200, 1), (200, 60), (160, 8), (160, 40)]) {
            fx.render(width, height);
        }
    }
    Ok(())
}

#[test]
fn role_turns_start_at_the_latest_same_agent_driver_boundary() -> anyhow::Result<()> {
    let mut fx = Fixture::new()?;
    let sid = &fx.console.sid;
    let conn = &fx.ctx.store.conn;
    let next = db::event(conn, sid, EventInput { kind: "turn", role: Some(Role::Reviewer), task: None,
        parent: None, text: "Resume with same agent", payload: json!({"agent":"agy"}) })?;
    db::event(conn, sid, EventInput { kind: "driver_start", role: Some(Role::Reviewer), task: None,
        parent: Some(next), text: "", payload: Value::Null })?;
    conn.execute("UPDATE crew_roles SET native_id='new-native-id' WHERE session_id=?1 AND role='reviewer'", [sid])?;
    fx.console.refresh(&fx.ctx)?;
    let role = fx.console.data.roles.iter().find(|role| role.role == Role::Reviewer).unwrap();
    assert_eq!((role.native.as_deref(), role.turns), (Some("new-native-id"), 1));
    Ok(())
}

#[test]
fn plan_uses_only_recorded_context_subagents_and_checks() -> anyhow::Result<()> {
    let mut fx = Fixture::new()?;
    let sid = &fx.console.sid;
    let add = |kind, parent, text, payload| db::event(&fx.ctx.store.conn, sid,
        EventInput { kind, role: Some(Role::Planner), task: None, parent, text, payload });
    let parent = add("turn", None, "Update the plan", json!({"agent":"claude"}))?;
    let memory = add("tool_start", Some(parent), r#"{"query":"crew CLI"}"#, json!({"name":"memory_query"}))?;
    add("tool_result", Some(memory), "1 hit", json!({"ok":true}))?;
    let history = add("tool_start", Some(parent), r#"{"query":"session abc"}"#, json!({"name":"history_search"}))?;
    add("tool_result", Some(history), "1 hit", json!({"ok":true}))?;
    let explore = add("subagent_start", Some(parent), "Find CLI tests", json!({"name":"Explore"}))?;
    add("tool_start", Some(explore), "Cargo.toml", json!({"name":"Read"}))?;
    add("tool_result", Some(explore), "Finished", json!({"tokens":31000}))?;
    add("plan", Some(parent), "Plan submitted", json!({"first":1,"last":3,"test":true,"review":false}))?;
    add("tool_start", Some(parent), r#"{"query":"lookup after submission"}"#, json!({"name":"history_search"}))?;
    fx.console.refresh(&fx.ctx)?;
    let out = full(&fx.render(160, 40));
    for text in ["used memory and history", "Context  memory: crew CLI", "history: session abc",
        "Subagent  Explore · Find CLI tests · 1 tool · 31k tok",
        "Each task: Executor, then Tester (verification) when the task changes files", "Show crew ls and the session state."] {
        assert!(out.contains(text), "{text}\n{out}");
    }
    assert!(!out.contains("lookup after submission") && !out.contains("then Reviewer (diff)"), "{out}");
    Ok(())
}

#[test]
fn console_displays_usage_by_task_and_role() -> anyhow::Result<()> {
    let mut fx = Fixture::new()?;
    let conn = &fx.ctx.store.conn;
    let sid = &fx.console.sid;
    let task = fx.console.data.tasks[0].id;
    for (role, id, input, cache, output) in [
        (Role::Executor, Some(task), Some(10000), Some(42000), Some(2000)),
        (Role::Reviewer, Some(task), None, None, Some(6000)),
        (Role::Planner, None, None, None, None),
    ] {
        db::event(conn, sid, EventInput { kind: "turn_usage", role: Some(role), task: id, parent: None,
            text: "", payload: json!({"task_ord":id.map(|_| 1),"input":input,"cache_read":cache,"output":output}) })?;
    }
    fx.console.refresh(&fx.ctx)?;
    fx.key(KeyCode::Char('2'))?;
    let plan = body(&fx.render(160, 40));
    let breakdown = "18k tok · 42k cache · Executor 12k · Reviewer 6k";
    assert!(plan.contains(&format!("Usage  {breakdown}")), "{plan}");
    for (w, h) in [(160, 8), (60, 16), (50, 30)] {
        fx.key(KeyCode::Home)?;
        let mut screen = full(&fx.render(w, h));
        for _ in 0..15 {
            if screen.contains("Usage") { break; }
            fx.key(KeyCode::Down)?;
            screen = full(&fx.render(w, h));
        }
        assert!(screen.contains("Usage"), "{screen}");
    }
    fx.reviewer()?;
    let roles = body(&fx.render(160, 40));
    for part in ["Tokens        — in · 6k out · — cache", "Usage by task", "General  — tok · Planner —", &format!("Task 1  {breakdown}")] {
        assert!(roles.contains(part), "{part}\n{roles}");
    }
    for (w, h) in [(160, 8), (60, 16), (50, 30)] {
        fx.console.roles_view.reset_scroll();
        let mut screen = full(&fx.render(w, h));
        for _ in 0..fx.console.roles_view.max.get() {
            if screen.contains("Usage by task") { break; }
            fx.key(KeyCode::PageDown)?;
            screen = full(&fx.render(w, h));
        }
        assert!(screen.contains("Usage by task"), "{screen}");
    }
    Ok(())
}
