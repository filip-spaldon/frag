//! Render tests (ratatui TestBackend) and key-handling state tests over an in-memory store.

use super::app::*;
use super::ui;
use crate::cli::Ctx;
use crate::config::{Config, Paths};
use crate::model::{AgentKind, ItemKind, ParsedItem, SegmentMeta, SideQa, ToolCall, ToolOutput};
use crate::store::{SearchHit, SegmentUpsert, Store};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

struct Fx {
    app: App,
    dir: tempfile::TempDir,
    claude_sid: String,
    mixed_sid: String,
}

fn item(r: &str, kind: ItemKind, text: &str, starts: bool) -> ParsedItem {
    ParsedItem { source_ref: r.into(), kind, text: Some(text.into()), tool: None, ts: None, starts_turn: starts }
}

fn seg(st: &Store, agent: AgentKind, id: &str, path: &str, cwd: &str, title: &str, items: Vec<ParsedItem>) -> String {
    let meta = SegmentMeta { title: Some(title.into()), model: Some("m-1".into()), effort: Some("low".into()), ..Default::default() };
    let s = st
        .upsert_segment(&SegmentUpsert { agent, native_id: id, transcript_path: path, cwd, meta: &meta })
        .unwrap();
    st.insert_items(&s, &items).unwrap();
    st.refresh_segment_stats(&s).unwrap();
    s
}

fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_home(dir.path());
    paths.ensure().unwrap();
    let store = Store::open_in_memory().unwrap();
    let mut tool = item("3", ItemKind::Tool, "", false);
    tool.text = None;
    tool.tool = Some(ToolCall { call_id: "c1".into(), name: "Bash".into(), input: "{}".into(), marker: "Bash ls".into(), ..Default::default() });
    let a_path = paths.claude_root().join("a1.jsonl");
    let a = seg(
        &store,
        AgentKind::Claude,
        "a1",
        &a_path.to_string_lossy(),
        "/work/alpha",
        "Fix the pelican bug",
        vec![
            item("1", ItemKind::User, "find the pelican bug", true),
            item("2", ItemKind::Assistant, "looking at it now", false),
            tool,
            item("4", ItemKind::User, "thanks, next", true),
            item("5", ItemKind::Assistant, "done", false),
        ],
    );
    store.apply_outputs(&a, &[ToolOutput { call_id: "c1".into(), output: "src/main.rs\nCargo.toml".into(), is_error: false }]).unwrap();
    let b = seg(&store, AgentKind::Claude, "b1", "/nonexistent/b1.jsonl", "/work/beta", "Write docs", vec![item("1", ItemKind::User, "write the docs", true), item("2", ItemKind::Assistant, "ok", false)]);
    let c = seg(&store, AgentKind::Codex, "c1", "/nonexistent/c1.jsonl", "/work/beta", "Codex part", vec![item("1", ItemKind::User, "continue docs", true), item("2", ItemKind::Assistant, "sure", false)]);
    let sa = store.ensure_session_for_segment(&a).unwrap();
    let sb = store.ensure_session_for_segment(&b).unwrap();
    store.attach_segment(&c, &sb).unwrap();
    let ctx = Ctx { paths, cfg: Config::default(), store };
    let app = App::with_cwd(ctx, "/work/alpha".into());
    Fx { app, dir, claude_sid: sa, mixed_sid: sb }
}

fn render_terminal(app: &mut App, w: u16, h: u16) -> Terminal<TestBackend> {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| ui::draw(f, app)).unwrap();
    t
}

fn render_buffer(app: &mut App, w: u16, h: u16) -> ratatui::buffer::Buffer {
    render_terminal(app, w, h).backend().buffer().clone()
}

fn buffer_text(b: &ratatui::buffer::Buffer) -> String {
    (0..b.area.height).map(|y| (0..b.area.width).map(|x| b[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>().join("\n")
}

fn render(app: &mut App, w: u16, h: u16) -> String {
    buffer_text(&render_buffer(app, w, h))
}

fn styled_text(b: &ratatui::buffer::Buffer, text: &str, style: ratatui::style::Style) -> bool {
    b.content.chunks_exact(usize::from(b.area.width)).any(|row| {
        row.windows(text.chars().count()).any(|cells| {
            cells.iter().map(|cell| cell.symbol()).collect::<String>() == text
                && cells.iter().all(|cell| style.fg.is_none_or(|fg| cell.fg == fg)
                    && style.bg.is_none_or(|bg| cell.bg == bg)
                    && cell.modifier.contains(style.add_modifier))
        })
    })
}

fn ch(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
}
fn code(c: KeyCode) -> KeyEvent {
    KeyEvent::new(c, KeyModifiers::NONE)
}
fn type_str(app: &mut App, s: &str) {
    for c in s.chars() {
        app.on_key(ch(c));
    }
}
fn selected_title(app: &App) -> String {
    app.selected().unwrap().title.clone()
}

#[test]
fn list_renders_columns() {
    let mut f = fx();
    let out = render(&mut f.app, 120, 14);
    assert!(out.contains("Session") && out.contains("Tokens") && out.contains("Last active"), "{out}");
    assert!(out.contains("Fix the pelican bug") && out.contains("Write docs"), "{out}");
    assert!(out.contains("State") && out.contains("native"), "{out}");
    assert!(out.contains("<1k") && !out.contains("<1k tok") && out.contains("/work/beta"), "{out}");
    assert!(out.contains("Active 2") && out.contains("Archived 0") && out.contains("Trash 0"), "tab counts: {out}");
}

#[test]
fn list_navigation_and_views() {
    let mut f = fx();
    let first = selected_title(&f.app);
    f.app.on_key(ch('j'));
    assert_ne!(selected_title(&f.app), first);
    f.app.on_key(ch('g'));
    assert_eq!(selected_title(&f.app), first);
    f.app.on_key(ch('G'));
    assert_eq!(f.app.sel, 1);
    f.app.on_key(code(KeyCode::Up));
    assert_eq!(f.app.sel, 0);

    // archive, view switch, reopen
    f.app.on_key(ch('a'));
    assert_eq!(f.app.sessions.len(), 1);
    f.app.on_key(ch('A'));
    assert_eq!(f.app.view, View::Archived);
    assert_eq!(f.app.sessions.len(), 1);
    f.app.on_key(ch('r'));
    assert_eq!(f.app.sessions.len(), 0);
    f.app.on_key(ch('A'));
    assert_eq!(f.app.view, View::Hidden);
    assert_eq!(f.app.sessions.len(), 0, "fixture sessions are not noise");
    f.app.on_key(ch('A'));
    f.app.on_key(ch('A'));
    assert_eq!(f.app.view, View::Active);
    assert_eq!(f.app.sessions.len(), 2);
}

#[test]
fn filter_cycles_agent_and_cwd() {
    let mut f = fx();
    f.app.on_key(ch('f')); // claude
    assert_eq!(f.app.sessions.len(), 2);
    f.app.on_key(ch('f')); // codex: only the mixed session
    assert_eq!(f.app.sessions.len(), 1);
    assert_eq!(f.app.sessions[0].id, f.mixed_sid);
    f.app.on_key(ch('f')); // cwd = /work/alpha
    assert_eq!(f.app.sessions.len(), 1);
    assert_eq!(f.app.sessions[0].id, f.claude_sid);
    f.app.on_key(ch('f')); // all
    assert_eq!(f.app.sessions.len(), 2);
}

/// Moves the fixture's in-memory store into a file store (a crew needs the file DB), with a
/// mock crew source so no real agent can start.
fn use_file_store(f: &mut Fx) {
    let path = f.app.ctx.paths.db.to_string_lossy().into_owned();
    f.app.ctx.store.conn.execute("VACUUM INTO ?1", [&path]).unwrap();
    f.app.ctx.store = Store::open(&f.app.ctx.paths.db).unwrap();
    // A crew works in an existing folder.
    f.app.ctx.store.conn.execute("UPDATE sessions SET cwd=?1", [f.dir.path().to_string_lossy()]).unwrap();
    f.app.ctx.store.conn.execute("UPDATE segments SET cwd=?1", [f.dir.path().to_string_lossy()]).unwrap();
    f.app.ctx.cfg.crew.changes = crate::crew::model::Changes::Off;
    f.app.crew_mock = Some(crate::crew::driver::mock::Script::default());
    f.app.reload();
}

/// The crew that continues `old`, from its `continued` event.
fn continuing_crew(f: &Fx, old: &str) -> Option<String> {
    f.app.ctx.store.conn.query_row(
        "SELECT session_id FROM crew_events WHERE kind='continued' AND json_extract(payload_json,'$.session')=?1", [old], |r| r.get(0)).ok()
}

/// Confirms the dialog that `enter` on an old session opened; no crew exists before that.
fn confirm_continue(f: &mut Fx) {
    let Some(Dialog::CrewNew(form)) = &f.app.dialog else {
        panic!("expected the continue dialog: {:?}", f.app.msg.as_ref().map(|m| &m.text))
    };
    let old = form.continues.clone().expect("a continued session");
    assert!(continuing_crew(f, &old).is_none(), "nothing starts before the user confirms");
    f.app.on_key(code(KeyCode::Enter));
    settle_crew_start(&mut f.app);
    assert!(matches!(f.app.screen, Screen::Console(_)), "continuing {old} failed: {:?}",
        match &f.app.dialog {
            Some(Dialog::CrewNew(form)) => form.error.as_deref(),
            _ => f.app.msg.as_ref().map(|message| message.text.as_str()),
        });
}

fn settle_crew_start(app: &mut App) {
    wait_until("crew start", || {
        app.tick();
        !matches!(&app.dialog, Some(Dialog::CrewNew(form)) if form.starting)
    });
}

#[test]
fn o_on_the_list_starts_no_agent() {
    let mut f = fx();
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.on_key(ch('o'));
    assert!(f.app.pending.is_none() && f.app.dialog.is_none());
    assert!(matches!(f.app.screen, Screen::List));
    let out = render(&mut f.app, 160, 8);
    assert!(!out.contains("o resume") && !out.contains("resume"), "{out}");
}

#[test]
fn enter_continues_an_old_session_as_a_crew() {
    let mut f = fx();
    use_file_store(&mut f);
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    confirm_continue(&mut f);
    assert!(f.app.pending.is_none());
    let crew = continuing_crew(&f, &f.claude_sid).expect("a crew continues the session");
    assert!(matches!(&f.app.screen, Screen::Console(c) if c.sid == crew));
    f.app.shutdown();
}

#[test]
fn continuing_an_old_session_uses_only_configured_agents() -> anyhow::Result<()> {
    let mut f = fx();
    use_file_store(&mut f);
    f.app.ctx.cfg.frag.agents = vec!["codex".into()];
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    // Another preset and back still offers only agents that are set up.
    fn preset(f: &mut Fx, key: KeyCode, name: &str) {
        f.app.on_key(code(key));
        let Some(Dialog::CrewNew(form)) = &f.app.dialog else { panic!("expected the continue dialog") };
        assert_eq!(form.preset, name);
        assert!(form.roles.values().flatten().all(|spec| spec.agent == AgentKind::Codex), "{name}");
    }
    f.app.on_key(code(KeyCode::Up));
    preset(&mut f, KeyCode::Right, "cheap");
    preset(&mut f, KeyCode::Left, "default");
    confirm_continue(&mut f);
    let sid = continuing_crew(&f, &f.claude_sid).expect("a crew with configured agents");
    let roles = crate::crew::db::crew(&f.app.ctx.store.conn, &sid)?.roles;
    assert!(roles.values().all(|role| role.as_ref().is_some_and(|spec| spec.agent == AgentKind::Codex)));
    f.app.shutdown();
    Ok(())
}

#[test]
fn search_enter_routes_input_to_the_new_crew_and_esc_restores_search() {
    let mut f = fx();
    use_file_store(&mut f);
    f.app.on_key(ch('/'));
    type_str(&mut f.app, "pelican");
    // The dialog shows over the search, and esc goes back to it.
    f.app.on_key(code(KeyCode::Enter));
    assert!(render(&mut f.app, 120, 30).contains("Continue as crew"));
    f.app.on_key(code(KeyCode::Esc));
    assert_eq!(f.app.search.as_ref().map(|s| s.query.text()), Some("pelican"));
    f.app.on_key(code(KeyCode::Enter));
    confirm_continue(&mut f);
    let sid = continuing_crew(&f, &f.claude_sid).expect("a crew continues the search hit");
    assert!(f.app.search.is_none());
    type_str(&mut f.app, "crew input");
    assert!(matches!(&f.app.screen, Screen::Console(c) if c.sid == sid && c.draft() == "crew input"));
    f.app.on_key(code(KeyCode::Esc));
    assert_eq!(f.app.search.as_ref().map(|s| s.query.text()), Some("pelican"));
    f.app.shutdown();
}

#[test]
fn detail_continues_the_shown_session_when_it_is_outside_the_list_filter() {
    let mut f = fx();
    use_file_store(&mut f);
    f.app.sessions.retain(|session| session.id != f.claude_sid);
    f.app.sel = 0;
    f.app.open_detail(&f.claude_sid, None);
    f.app.on_key(code(KeyCode::Enter));
    confirm_continue(&mut f);
    assert!(continuing_crew(&f, &f.claude_sid).is_some());
    assert!(continuing_crew(&f, &f.mixed_sid).is_none());
    f.app.shutdown();
}

#[test]
fn search_enter_on_a_team_crew_keeps_it_read_only() -> anyhow::Result<()> {
    let mut f = fx();
    team_workspace(&mut f);
    f.app.ctx.store.set_session_workspace(&f.claude_sid, "frag-team", "ro")?;
    f.app.ctx.store.conn.execute("UPDATE sessions SET kind='crew' WHERE id=?1", [&f.claude_sid])?;
    use_file_store(&mut f);
    f.app.on_key(ch('w'));
    f.app.on_key(ch('/'));
    type_str(&mut f.app, "pelican");
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(f.app.screen, Screen::Detail(_)));
    assert!(render(&mut f.app, 120, 30).contains("read-only"));
    assert!(continuing_crew(&f, &f.claude_sid).is_none());
    Ok(())
}

#[test]
fn enter_hint_says_open_only_for_a_team_crew_row() -> anyhow::Result<()> {
    let mut f = fx();
    team_workspace(&mut f);
    f.app.ctx.store.set_session_workspace(&f.claude_sid, "frag-team", "ro")?;
    f.app.ctx.store.set_session_workspace(&f.mixed_sid, "frag-team", "ro")?;
    f.app.ctx.store.conn.execute("UPDATE sessions SET kind='crew' WHERE id=?1", [&f.claude_sid])?;
    f.app.on_key(ch('w'));
    let select = |app: &mut App, sid: &str| {
        app.sel = app.list_rows.iter().position(|r| matches!(r, ListRow::Local { session, .. } if session.id == sid)).unwrap();
    };
    select(&mut f.app, &f.claude_sid);
    assert!(f.app.selected_opens_crew());
    select(&mut f.app, &f.mixed_sid);
    assert!(!f.app.selected_opens_crew());
    Ok(())
}

#[test]
fn detail_labels_native_workspace_imports() {
    let mut f = fx();
    let store = &f.app.ctx.store;
    let segments = store.session_segments(&f.mixed_sid).unwrap();
    store.mark_imported_prefix(&segments[1].id, 10).unwrap();
    f.app.open_detail(&f.mixed_sid, None);
    let shown = render(&mut f.app, 120, 30);
    assert!(shown.contains("workspace import") && shown.contains("native session"), "{shown}");
    assert!(!shown.contains("transfer"), "{shown}");
}

#[test]
fn enter_on_mixed_session_continues_it_as_a_crew() {
    let mut f = fx();
    let cwd = f.dir.path();
    let native_id = "01a1f4d8-109c-7973-9e6f-a2409f8b6982";
    let rollout = cwd.join(format!("rollout-2026-12-11T10-00-00-{native_id}.jsonl"));
    std::fs::write(&rollout, "").unwrap();
    let store = &f.app.ctx.store;
    let first = store.session_segments(&f.mixed_sid).unwrap()[0].id.clone();
    let last = seg(store, AgentKind::Codex, native_id, rollout.to_str().unwrap(), cwd.to_str().unwrap(),
        "Continued docs", vec![item("1", ItemKind::Assistant, "docs are done", false)]);
    store.attach_segment(&last, &f.mixed_sid).unwrap();
    store.conn.execute(
        "UPDATE segments SET origin='transferred', transferred_from=?2 WHERE id=?1",
        [&last, &first],
    ).unwrap();
    f.app.ctx.cfg.agents.claude.binary = "/bin/false".into();
    f.app.ctx.cfg.agents.codex.binary = "/bin/true".into();
    f.app.reload();
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.mixed_sid).unwrap();
    f.app.open_detail(&f.mixed_sid, None);
    let shown = render(&mut f.app, 120, 30);
    assert!(shown.contains("transfer from #1") && shown.contains("continue docs"), "{shown}");
    f.app.on_key(code(KeyCode::Esc));
    // `o` starts no agent; enter continues the session as a crew, with no native resume.
    f.app.on_key(ch('o'));
    assert!(f.app.dialog.is_none() && f.app.pending.is_none());
    use_file_store(&mut f);
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.mixed_sid).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    confirm_continue(&mut f);
    assert!(continuing_crew(&f, &f.mixed_sid).is_some());
    let launches: i64 = f.app.ctx.store.conn.query_row("SELECT COUNT(*) FROM launches", [], |r| r.get(0)).unwrap();
    assert_eq!(launches, 0);
    assert_eq!(f.app.ctx.store.session_segments(&f.mixed_sid).unwrap().len(), 3);
    f.app.shutdown();
}

#[test]
fn detail_renders_dialog_and_tool_outputs() {
    let mut f = fx();
    let idx = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.sel = idx;
    f.app.on_key(ch('v'));
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("You  #1") && out.contains("find the pelican bug"), "{out}");
    assert!(out.contains("Claude") && out.contains("looking at it now"), "{out}");
    assert!(out.contains("▸ Bash  ls"), "tool call: {out}");
    assert!(out.contains("m-1") && out.contains("native session"), "segments: {out}");
    assert!(out.contains("Dialog size") && out.contains("Tool I/O"), "{out}");
    assert!(!out.contains("Cargo.toml"), "outputs hidden by default: {out}");
    f.app.on_key(ch('o'));
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("│ Cargo.toml"), "outputs shown after o: {out}");
    f.app.on_key(code(KeyCode::Esc));
    assert!(matches!(f.app.screen, Screen::List));
}

#[test]
fn detail_shows_side_questions_where_they_were_asked() {
    let mut f = fx();
    let at = |r: &str, kind: ItemKind, text: &str, starts: bool, ts: i64| ParsedItem { ts: Some(ts), ..item(r, kind, text, starts) };
    let st = &f.app.ctx.store;
    let g = seg(
        st,
        AgentKind::Codex,
        "x1",
        "/nonexistent/x1.jsonl",
        "/work/alpha",
        "Side questions",
        vec![
            at("1", ItemKind::User, "find the albatross", true, 1_000),
            at("2", ItemKind::Assistant, "found it", false, 2_000),
            at("3", ItemKind::User, "now fix it", true, 5_000),
            at("4", ItemKind::Assistant, "fixed", false, 6_000),
        ],
    );
    let sid = st.ensure_session_for_segment(&g).unwrap();
    let qa = |key: &str, at: i64, q: &str, a: Option<&str>| SideQa { key: key.into(), asked_at: Some(at), question: q.into(), answer: a.map(str::to_string) };
    st.upsert_side_questions(AgentKind::Codex, "x1", "/side", None, &[qa("s#1", 3_000, "what is 2+2? answer FOUR-SIDE", Some("FOUR-SIDE"))]).unwrap();
    st.upsert_side_questions(AgentKind::Codex, "x1", "/side", None, &[qa("s#2", 7_000, "still there?", None)]).unwrap();
    // Claude keeps no answer; without a time the question follows the last turn.
    let none = SideQa { key: "a1@0".into(), asked_at: None, question: "claude side question".into(), answer: None };
    st.upsert_side_questions(AgentKind::Claude, "a1", "/history", None, &[none]).unwrap();
    f.app.open_detail(&sid, None);
    let out = render(&mut f.app, 100, 40);
    let pos = |w: &str| out.find(w).unwrap_or_else(|| panic!("{w}: {out}"));
    let order = ["found it", "btw  Codex", "what is 2+2? answer FOUR-SIDE", "  FOUR-SIDE", "now fix it", "fixed", "still there?", "no answer recorded"];
    assert!(order.windows(2).all(|w| pos(w[0]) < pos(w[1])), "{out}");
    // The main conversation items exclude side questions.
    assert!(st_items_without_side(&f.app, &sid));
    let claude = f.claude_sid.clone();
    f.app.open_detail(&claude, None);
    let out = render(&mut f.app, 100, 40);
    assert!(out.find("done").unwrap() < out.find("btw  Claude").unwrap(), "{out}");
    assert!(out.contains("claude side question") && out.contains("answer not saved by Claude Code"), "{out}");
    for (w, h) in [(160, 8), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(!out.is_empty());
    }
}

fn st_items_without_side(app: &App, sid: &str) -> bool {
    app.ctx.store.session_items(sid, true).unwrap().iter().all(|i| !i.text.as_deref().unwrap_or("").contains("FOUR-SIDE"))
}

#[test]
fn detail_scrolls() {
    let mut f = fx();
    f.app.on_key(ch('v'));
    render(&mut f.app, 100, 12);
    f.app.on_key(ch('j'));
    f.app.on_key(ch('G'));
    let Screen::Detail(d) = &f.app.screen else { panic!("not in detail") };
    assert!(d.scroll <= d.lines.len());
    f.app.on_key(ch('g'));
    let Screen::Detail(d) = &f.app.screen else { panic!() };
    assert_eq!(d.scroll, 0);
}

#[test]
fn search_opens_detail_at_turn() {
    let mut f = fx();
    f.app.on_key(ch('/'));
    type_str(&mut f.app, "docs");
    let out = render(&mut f.app, 100, 12);
    assert!(out.contains("/ docs"), "{out}");
    let s = f.app.search.as_ref().unwrap();
    assert!(!s.hits.is_empty());
    // Enter continues the matching session as a crew; the search stays behind the console.
    use_file_store(&mut f);
    f.app.on_key(code(KeyCode::Enter));
    confirm_continue(&mut f);
    assert!(continuing_crew(&f, &f.mixed_sid).is_some());
    assert!(f.app.pending.is_none() && f.app.dialog.is_none() && f.app.search.is_none());
    f.app.on_key(code(KeyCode::Esc));
    // tab opens the details at that prompt.
    f.app.on_key(code(KeyCode::Tab));
    assert!(f.app.search.is_none());
    let Screen::Detail(d) = &f.app.screen else { panic!("detail expected") };
    assert_eq!(d.session.id, f.mixed_sid);
    // esc goes back to the search, query and selection kept.
    f.app.on_key(code(KeyCode::Esc));
    assert!(matches!(f.app.screen, Screen::List));
    assert_eq!(f.app.search.as_ref().map(|s| s.query.text()), Some("docs"));
    f.app.shutdown();
}

#[test]
fn enter_on_a_match_of_a_single_agent_session_continues_it_as_a_crew() {
    let mut f = fx();
    use_file_store(&mut f);
    f.app.on_key(ch('/'));
    type_str(&mut f.app, "pelican");
    f.app.on_key(code(KeyCode::Enter));
    confirm_continue(&mut f);
    assert!(continuing_crew(&f, &f.claude_sid).is_some());
    f.app.shutdown();
}

#[test]
fn search_groups_hits_by_session() {
    let mut f = fx();
    f.app.on_key(ch('/'));
    type_str(&mut f.app, "docs");
    let out = render(&mut f.app, 120, 20);
    let s = f.app.search.as_ref().unwrap();
    // Both hits are in the mixed session; inside the group the newest comes first.
    assert_eq!(s.hits.iter().map(|h| h.turn).collect::<Vec<_>>(), vec![2, 1]);
    assert!(out.contains("2 matches in 1 session"), "{out}");
    assert!(out.contains("Write docs") && out.contains("Claude, Codex · /work/beta · 2 matches"), "group header: {out}");
    assert!(out.contains("Prompt") && out.contains("Time") && out.contains("Match"), "{out}");
    assert!(out.contains("#1") && out.contains("#2") && out.contains("You"), "{out}");
}

#[test]
fn group_hits_orders_by_date() {
    let hit = |id: i64, sid: &str, turn: i64, ts: Option<i64>| SearchHit {
        item_id: id,
        session_id: sid.into(),
        session_title: sid.into(),
        segment_id: "g".into(),
        turn,
        kind: ItemKind::User,
        snippet: String::new(),
        agent: AgentKind::Claude,
        tool_name: None,
        ts,
    };
    let hits = vec![hit(1, "b", 5, Some(50)), hit(2, "a", 3, Some(30)), hit(3, "b", 1, Some(10)), hit(4, "a", 9, Some(90)), hit(5, "c", 2, None)];
    // Session a was active last, then b; c has no time at all.
    let active = |sid: &str| match sid {
        "a" => Some(100),
        "b" => Some(60),
        _ => None,
    };
    let got: Vec<(String, i64)> = group_hits(hits, active).iter().map(|h| (h.session_id.clone(), h.turn)).collect();
    let want = [("a", 9), ("a", 3), ("b", 5), ("b", 1), ("c", 2)];
    assert_eq!(got, want.map(|(s, t)| (s.to_string(), t)));
}

#[test]
fn search_hit_in_second_segment_uses_session_turn() {
    let mut f = fx();
    f.app.on_key(ch('/'));
    type_str(&mut f.app, "continue");
    f.app.on_key(code(KeyCode::Tab));
    let Screen::Detail(d) = &mut f.app.screen else { panic!() };
    d.ensure_lines(80);
    // The Codex segment follows the one-turn Claude segment: the hit is session turn 2, and the
    // detail opens there (not at 2 + the segment offset).
    assert_eq!(d.lines[d.scroll].text(), "You  #2");
    assert!(d.lines[d.scroll - 1].text().contains("Continued in Codex"), "segment rule");
}

#[test]
fn folder_state_classifies_paths() {
    let f = fx();
    let file = f.dir.path().join("a-file");
    std::fs::write(&file, "x").unwrap();
    assert_eq!(folder_state(f.dir.path(), &f.dir.path().to_string_lossy()), FolderState::Exists);
    assert_eq!(folder_state(f.dir.path(), "~/a-file"), FolderState::NotDir);
    assert_eq!(folder_state(f.dir.path(), "~/missing"), FolderState::Missing);
    assert_eq!(folder_state(f.dir.path(), " "), FolderState::Empty);
}

#[test]
fn delete_trashes_frag_record_only() {
    let mut f = fx();
    let n = f.app.sessions.len();
    f.app.on_key(ch('d'));
    let out = render(&mut f.app, 110, 24);
    assert!(out.contains("native transcripts stay untouched"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(f.app.sessions.len(), n - 1);
    f.app.on_key(ch('A'));
    f.app.on_key(ch('A'));
    f.app.on_key(ch('A'));
    assert_eq!(f.app.view, View::Trashed);
    assert_eq!(f.app.sessions.len(), 1);
}

#[test]
fn ctrl_modifiers_do_not_trigger_list_actions_and_wrap_line_handles_zero_width() {
    let mut f = fx();
    let n = f.app.sessions.len();
    f.app.on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert!(f.app.dialog.is_none(), "Ctrl+d must not open delete dialog");
    f.app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    assert_eq!(f.app.sessions.len(), n, "Ctrl+a must not archive session");
    let wrapped = ui::wrap_line(&ratatui::text::Line::raw("abc\x1b[31mdef"), 0);
    assert!(!wrapped.is_empty());
    let joined: String = wrapped.iter().flat_map(|l| l.spans.iter().map(|s| s.content.as_ref())).collect();
    assert!(!joined.contains('\x1b'), "control chars must be sanitized: {joined:?}");
    let centered_short = ui::wrap_line(&ratatui::text::Line::raw("hello").centered(), 20);
    assert_eq!(centered_short.len(), 1);
    assert_eq!(centered_short[0].alignment, Some(ratatui::layout::Alignment::Center));
    let centered_wrapped = ui::wrap_line(&ratatui::text::Line::raw("hello world").centered(), 6);
    assert!(centered_wrapped.len() >= 2);
    assert!(centered_wrapped.iter().all(|l| l.alignment == Some(ratatui::layout::Alignment::Center)));
}

#[test]
fn wrap_line_counts_wide_characters_as_two_cells() {
    // 48 Han characters need 96 cells: at 48 columns that is two full rows, none clipped.
    let text = "漢".repeat(48);
    let wrapped = ui::wrap_line(&ratatui::text::Line::raw(text.clone()), 48);
    assert_eq!(wrapped.len(), 2);
    assert!(wrapped.iter().all(|l| l.width() <= 48));
    let joined: String = wrapped.iter().flat_map(|l| l.spans.iter().map(|s| s.content.as_ref())).collect();
    assert_eq!(joined, text);
    // An odd width leaves the last cell empty instead of splitting a character.
    assert!(ui::wrap_line(&ratatui::text::Line::raw("漢漢漢"), 5).iter().all(|l| l.width() <= 5));
}

#[test]
fn native_delete_requires_typing_yes() {
    let mut f = fx();
    let idx = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.sel = idx;
    let file = f.app.ctx.paths.claude_root().join("a1.jsonl");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "x").unwrap();
    f.app.on_key(ch('d'));
    f.app.on_key(code(KeyCode::Tab));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Purging is irreversible") && out.contains("Type yes"), "{out}");
    assert!(out.contains("a1.jsonl"), "lists the native file: {out}");
    // Enter without yes does nothing.
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.dialog.is_some() && file.exists());
    type_str(&mut f.app, "ye");
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.dialog.is_some() && file.exists(), "partial yes is not enough");
    type_str(&mut f.app, "s");
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.dialog.is_none());
    assert!(!file.exists(), "native file moved to the trash");
    assert!(crate::trash::session_dir(&f.app.ctx.paths, &f.claude_sid).join("manifest.json").exists());
    // Reopen restores it.
    f.app.on_key(ch('A'));
    f.app.on_key(ch('A'));
    f.app.on_key(ch('A'));
    f.app.on_key(ch('r'));
    assert!(file.exists());
}

#[test]
fn attach_picks_segment_then_target() {
    let mut f = fx();
    let idx = f.app.sessions.iter().position(|s| s.id == f.mixed_sid).unwrap();
    f.app.sel = idx;
    f.app.on_key(ch('m'));
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("Which segment"), "{out}");
    f.app.on_key(code(KeyCode::Down)); // codex segment
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("Attach to which session"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    let a = f.app.ctx.store.session(&f.claude_sid).unwrap();
    assert_eq!(a.chain, vec![AgentKind::Claude, AgentKind::Codex]);
}

#[test]
fn help_and_quit() {
    let mut f = fx();
    f.app.on_key(ch('?'));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Keys") && out.contains("enter continues, tab shows details"), "{out}");
    assert!(out.contains("continue an old session as one"), "{out}");
    f.app.on_key(code(KeyCode::Esc));
    assert!(f.app.dialog.is_none() && !f.app.quit);
    f.app.on_key(ch('q'));
    assert!(f.app.quit);
}

#[test]
fn empty_view_message_and_tiny_terminal_do_not_panic() {
    let mut f = fx();
    f.app.on_key(ch('A'));
    f.app.on_key(ch('A'));
    let out = render(&mut f.app, 100, 10);
    assert!(out.contains("No sessions in this view"), "{out}");
    f.app.on_key(ch('n'));
    render(&mut f.app, 20, 5);
    f.app.on_key(code(KeyCode::Esc));
    f.app.on_key(ch('A'));
    f.app.on_key(ch('v'));
    render(&mut f.app, 12, 4);
}

#[test]
fn wrap_text_breaks_long_lines() {
    let w = wrap_text("alpha beta gamma delta", 11);
    assert_eq!(w, vec!["alpha beta", "gamma delta"]);
    let w = wrap_text(&"x".repeat(25), 10);
    assert_eq!(w.len(), 3);
    assert_eq!(w.concat(), "x".repeat(25));
    assert_eq!(wrap_text("a\n\nb", 10), vec!["a", "", "b"]);
}

#[test]
fn s_sorts_by_columns() {
    let mut f = fx();
    let titles = |app: &App| app.sessions.iter().map(|s| s.title.clone()).collect::<Vec<_>>();
    // From Last active, `s` moves to the first column: Session, A to Z.
    f.app.on_key(ch('s'));
    assert_eq!(f.app.sort, Sort { col: SortCol::Session, desc: false });
    assert_eq!(titles(&f.app), vec!["Fix the pelican bug", "Write docs"]);
    let out = render(&mut f.app, 120, 14);
    assert!(out.contains("Session ▲"), "{out}");
    // `S` reverses; the selection follows the session.
    let sel = selected_title(&f.app);
    f.app.on_key(ch('S'));
    assert_eq!(titles(&f.app), vec!["Write docs", "Fix the pelican bug"]);
    assert_eq!(selected_title(&f.app), sel);
    // State, then Folder (A to Z), then Prompts (largest first).
    f.app.on_key(ch('s'));
    assert_eq!(f.app.sort.col, SortCol::State);
    assert_eq!(titles(&f.app).len(), 2);
    f.app.on_key(ch('s'));
    assert_eq!(f.app.sort, Sort { col: SortCol::Folder, desc: false });
    assert_eq!(titles(&f.app)[0], "Fix the pelican bug");
    f.app.on_key(ch('s'));
    assert_eq!(f.app.sort, Sort { col: SortCol::Prompts, desc: true });
    let out = render(&mut f.app, 120, 14);
    assert!(out.contains("▼ Turns"), "{out}");
    // Hidden because is a column of the hidden view only.
    for _ in 0..3 {
        f.app.on_key(ch('s'));
    }
    assert_eq!(f.app.sort.col, SortCol::Session);
}

#[test]
fn footer_and_columns_fit_any_width() {
    let mut f = fx();
    let path = "/work/projects/acme/services/billing";
    f.app.sessions.iter_mut().find(|s| s.id == f.mixed_sid).unwrap().cwd = path.into();
    for w in [50u16, 70, 90, 110, 140] {
        let out = render(&mut f.app, w, 14);
        let lines: Vec<&str> = out.lines().collect();
        let footer = lines[lines.len() - 1];
        assert!(footer.contains("enter Continue") && footer.contains("q Quit") && !footer.contains("?"), "width {w}: {footer}");
        // The keys help sits at the top right on every width.
        assert!(lines[0].contains("◆") && lines[0].contains("Active 2") && lines[0].trim_end().ends_with("? Keys"), "width {w}: {}", lines[0]);
        assert!(out.contains("Session") && out.contains("Fix the pelican"), "width {w}: {out}");
    }
    let out = render(&mut f.app, 120, 14);
    assert!(out.contains("d Delete") && out.contains("s Sort") && out.contains("Tokens") && out.contains("Folder"), "{out}");
    assert!(out.contains(path), "{out}");
    // Narrow: the least important columns and hints go first.
    for w in [50, 60] {
        let out = render(&mut f.app, w, 30);
        assert!(!out.contains("Tokens") && !out.contains("d Delete") && out.contains("State"), "{out}");
        assert!(out.contains("Write docs"), "{out}");
    }
}

#[test]
fn rename_dialog_from_list_and_detail() {
    let mut f = fx();
    let sid = f.claude_sid.clone();
    let idx = f.app.sessions.iter().position(|s| s.id == sid).unwrap();
    f.app.sel = idx;

    // List view: `e` opens Rename pre-filled with current title; `esc` cancels.
    f.app.on_key(ch('e'));
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("Rename session") && out.contains("Fix the pelican"), "{out}");
    f.app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    let Some(Dialog::Rename(r)) = &f.app.dialog else { panic!("rename dialog") };
    assert!(r.title.is_empty());
    f.app.on_key(code(KeyCode::Esc));
    assert!(f.app.dialog.is_none());
    assert_eq!(f.app.ctx.store.session(&sid).unwrap().title, "Fix the pelican bug");

    // Submitting blank shows an error and keeps the dialog open; typing clears it and Enter saves.
    f.app.on_key(ch('e'));
    f.app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    f.app.on_key(code(KeyCode::Enter));
    let Some(Dialog::Rename(r)) = &f.app.dialog else { panic!("dialog kept open on error") };
    assert!(r.error.as_deref().unwrap_or("").contains("empty"));
    type_str(&mut f.app, "Renamed from list");
    let Some(Dialog::Rename(r)) = &f.app.dialog else { panic!() };
    assert!(r.error.is_none());
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.dialog.is_none());
    assert_eq!(f.app.ctx.store.session(&sid).unwrap().title, "Renamed from list");
    assert_eq!(f.app.selected().map(|s| s.id.as_str()), Some(sid.as_str()));
    assert_eq!(f.app.msg.as_ref().map(|m| m.text.as_str()), Some("renamed to Renamed from list"));

    // Detail view: `e` renames and updates the open detail view immediately.
    f.app.on_key(ch('v'));
    assert!(matches!(f.app.screen, Screen::Detail(_)));
    f.app.on_key(ch('e'));
    f.app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_str(&mut f.app, "Renamed from detail");
    f.app.on_key(code(KeyCode::Enter));
    let Screen::Detail(d) = &f.app.screen else { panic!("still in detail") };
    assert_eq!(d.session.title, "Renamed from detail");
    assert_eq!(f.app.ctx.store.session(&sid).unwrap().title, "Renamed from detail");
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("Renamed from detail"), "{out}");

    // Named flag prevents transcript sync from overwriting the user's title.
    f.app.ctx.store.sync_title(&sid, "Transcript override").unwrap();
    assert_eq!(f.app.ctx.store.session(&sid).unwrap().title, "Renamed from detail");
}

#[test]
fn every_column_shows_its_name_and_sort_arrow() {
    let mut f = fx();
    let header = |app: &mut App, w: u16| render(app, w, 20).lines().nth(3).unwrap_or("").to_string();
    // Default: Last active, newest first.
    for w in [100u16, 140] {
        let h = header(&mut f.app, w);
        assert!(h.contains("Last active ▼"), "width {w}: {h}");
    }
    let want = ["Session ▲", "State ▲", "Folder ▲", "▼ Turns", "▼ Tokens", "Last active ▼"];
    for (i, w) in want.iter().enumerate() {
        f.app.on_key(ch('s'));
        let h = header(&mut f.app, 120);
        assert!(h.contains(w), "column {i}: {h}");
        // The other names stay whole.
        for name in ["Session", "State", "Folder", "Turns", "Tokens", "Last active"] {
            assert!(h.contains(name), "column {i}, {name}: {h}");
        }
    }
    // A narrow screen keeps the sorted column.
    f.app.on_key(ch('s'));
    f.app.on_key(ch('s'));
    f.app.on_key(ch('s'));
    f.app.on_key(ch('s'));
    assert_eq!(f.app.sort.col, SortCol::Prompts);
    let h = header(&mut f.app, 60);
    assert!(h.contains("▼ Turns") && !h.contains("Tokens"), "{h}");
    // The hidden view's own column.
    f.app.on_key(code(KeyCode::Tab));
    f.app.on_key(code(KeyCode::Tab));
    assert_eq!(f.app.view, View::Hidden);
    f.app.sort = Sort { col: SortCol::Hidden, desc: false };
    let h = header(&mut f.app, 140);
    assert!(h.contains("Hidden because ▲"), "{h}");
}


#[test]
fn narrow_new_dialog_keeps_its_fields_and_keys() {
    let mut f = fx();
    f.app.on_key(ch('n'));
    let out = render(&mut f.app, 50, 24);
    for want in ["Claude", "Folder", "Title", "Start", "Preset"] {
        assert!(out.contains(want), "{want}:\n{out}");
    }
}

#[test]
fn settings_show_the_shared_layer_and_every_agents_mcp() {
    let mut f = fx();
    let home = f.dir.path().to_path_buf();
    let c = f.app.ctx.paths.config_dir.clone();
    std::fs::create_dir_all(c.join("skills/tidy")).unwrap();
    std::fs::write(c.join("skills/tidy/SKILL.md"), "---\nname: tidy\ndescription: Tidies things.\n---\n").unwrap();
    std::fs::write(home.join(".claude.json"), r#"{"mcpServers":{"web":{"type":"http","url":"http://x/mcp","headers":{"Authorization":"secret"}}}}"#).unwrap();
    f.app.on_key(ch(','));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Instructions") && out.contains("Skills") && out.contains("MCP") && out.contains("AGENTS.md"), "{out}");
    // Skills: who gets each; 2 takes it from Codex.
    f.app.on_key(code(KeyCode::Right));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("tidy") && out.contains("Tidies things.") && out.contains("Claude") && out.contains("Codex"), "{out}");
    f.app.on_key(ch('2'));
    assert!(!f.app.ctx.cfg.skill_enabled("tidy", AgentKind::Codex) && f.app.ctx.cfg.skill_enabled("tidy", AgentKind::Claude));
    // MCP: Claude's own server, copied for every agent after a second y.
    for _ in 0..5 {
        f.app.on_key(code(KeyCode::Right));
    }
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("web") && out.contains("your Claude · http://x/mcp"), "{out}");
    f.app.on_key(ch('y'));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("y again copies web") && out.contains("Authorization"), "{out}");
    f.app.on_key(ch('y'));
    let shared = crate::settings::shared_mcp(&f.app.ctx.paths).unwrap();
    assert_eq!(shared["web"].url.as_deref(), Some("http://x/mcp"));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("shared · http://x/mcp"), "{out}");
    f.app.on_key(code(KeyCode::Esc));
    assert!(f.app.dialog.is_none());
}

#[test]
fn a_short_strip_lists_sessions_and_keys() {
    let mut f = fx();
    // A terminal docked as a strip: tabs, column names, both sessions and the keys in 6 rows.
    let out = render(&mut f.app, 160, 6);
    assert!(out.contains("Session") && out.contains("Fix the pelican bug") && out.contains("Write docs"), "{out}");
    assert!(out.contains("1–2 of 2") && out.contains("q Quit"), "{out}");
}

#[test]
fn a_narrow_search_puts_the_session_title_on_its_own_line() {
    let mut f = fx();
    f.app.on_key(ch('/'));
    type_str(&mut f.app, "docs");
    let out = render(&mut f.app, 40, 20);
    let lines: Vec<&str> = out.lines().collect();
    let i = lines.iter().position(|l| l.contains("Write docs")).unwrap_or_else(|| panic!("{out}"));
    assert!(!lines[i].contains("Codex") && lines[i + 1].contains("Claude, Codex"), "{out}");
    assert!(!lines[i].contains('…'), "{out}");
}

#[test]
fn last_used_model_and_effort_preselect_unless_pinned() {
    let f = fx();
    let mut cfg = Config::default();
    // Fixture segments record model `m-1`, effort `low`.
    cfg.apply_last_used(&f.app.ctx.store, &f.app.ctx.paths);
    assert_eq!((cfg.agents.codex.default_model.as_str(), cfg.agents.codex.default_effort.as_str()), ("m-1", "low"));
    assert_eq!(cfg.agents.claude.default_model, "m-1");
    cfg.agents.claude.pinned_effort = true;
    cfg.agents.claude.default_effort = "max".into();
    cfg.apply_last_used(&f.app.ctx.store, &f.app.ctx.paths);
    assert_eq!(cfg.agents.claude.default_effort, "max");
}

#[test]
fn codex_home_model_newer_than_the_last_segment_wins() {
    let f = fx();
    let home = f.app.ctx.paths.codex_root();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.toml"), "model = \"picked\"\nmodel_reasoning_effort = \"high\"\n").unwrap();
    // Fixture segments have no activity time newer than now: the file wins.
    let mut cfg = Config::default();
    cfg.apply_last_used(&f.app.ctx.store, &f.app.ctx.paths);
    assert_eq!((cfg.agents.codex.default_model.as_str(), cfg.agents.codex.default_effort.as_str()), ("picked", "high"));
    // A segment active after the file change wins back.
    f.app.ctx.store.conn.execute("UPDATE segments SET last_activity_at=?1 WHERE agent='codex'", [crate::model::now_ms() + 60_000]).unwrap();
    let mut cfg = Config::default();
    cfg.apply_last_used(&f.app.ctx.store, &f.app.ctx.paths);
    assert_eq!(cfg.agents.codex.default_model, "m-1");
}

fn seed_memory_notes(f: &Fx) {
    let mem = f.app.ctx.paths.memory_dir();
    let ep_dir = f.app.ctx.paths.effective_episodes_dir(&f.app.ctx.cfg);
    std::fs::create_dir_all(mem.join("gotchas")).unwrap();
    std::fs::create_dir_all(&ep_dir).unwrap();
    std::fs::write(
        mem.join("MEMORY.md"),
        "---\nid: mem_index\nname: Memory Index\ndescription: Top-level memory index\nkind: rule\nscope: global\npinned: true\nstatus: active\n---\n\nSee [[gotchas/clippy.md]].\n",
    )
    .unwrap();
    std::fs::write(
        mem.join("gotchas/clippy.md"),
        "---\nid: mem_clippy\nname: Avoid cargo fmt\ndescription: Never run cargo fmt on frag\nkind: gotcha\nscope: project:frag\ntags: [rust, tui]\npinned: true\nstatus: active\n---\n\nFormat only edited lines.\x1b[31m\n",
    )
    .unwrap();
    std::fs::write(
        ep_dir.join("ep-1.md"),
        "---\nid: ep_1\nname: Episode trap\ndescription: Episode workaround note\nkind: episode\nscope: project:frag\npinned: false\nstatus: active\n---\n\nGotcha: always check retention.\n",
    )
    .unwrap();
    std::fs::write(
        mem.join("old-note.md"),
        "---\nid: mem_old\nname: Old Note\ndescription: Archived note\nkind: fact\nscope: global\npinned: false\nstatus: archived\n---\n\nRetired.\n",
    )
    .unwrap();
}

fn open_memory_tab(app: &mut App) {
    app.on_key(ch(','));
    for _ in 0..4 {
        app.on_key(code(KeyCode::Right));
    }
    let Some(Dialog::Settings(st)) = &app.dialog else { panic!("expected settings dialog") };
    assert_eq!(st.tab, crate::settings::Tab::Memory);
}

#[test]
fn memory_tab_lists_indexed_notes_and_renders_all_sizes() {
    let mut f = fx();
    seed_memory_notes(&f);
    open_memory_tab(&mut f.app);
    {
        let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!() };
        assert_eq!(st.memory_filter, crate::settings::MemoryFilter::Curated);
        let names: Vec<&str> = st.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["MEMORY.md", "gotchas/clippy.md"]);
        assert!(st.entries[1].detail.contains("[gotcha] frag · ★ · Never run cargo fmt on frag"), "{}", st.entries[1].detail);
    }
    // Select gotchas/clippy.md so preview loads it (with control chars in body).
    f.app.on_key(code(KeyCode::Down));
    for (w, h) in [(120u16, 30u16), (60, 16), (160, 8), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("Memory"), "{w}x{h}:\n{out}");
        assert!(out.contains("Filter: curated"), "{w}x{h}:\n{out}");
        assert!(out.contains("esc Close") || out.contains("esc"), "{w}x{h}:\n{out}");
        assert!(!out.contains('\x1b'), "{w}x{h} must sanitize control chars:\n{out}");
    }
    let wide = render(&mut f.app, 120, 30);
    assert!(wide.contains("kind: gotcha") && wide.contains("tags: rust, tui") && wide.contains("backlinks: MEMORY.md"), "{wide}");
    // Previewing never mutates memory_access_log.
    let logs: i64 = f.app.ctx.store.conn.query_row("SELECT COUNT(*) FROM memory_access_log", [], |r| r.get(0)).unwrap();
    assert_eq!(logs, 0);
}

#[test]
fn memory_tab_f_cycles_filters() {
    let mut f = fx();
    seed_memory_notes(&f);
    open_memory_tab(&mut f.app);
    // Ctrl+f must be ignored.
    f.app.on_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
    let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!() };
    assert_eq!(st.memory_filter, crate::settings::MemoryFilter::Curated);

    f.app.on_key(ch('f'));
    {
        let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!() };
        assert_eq!(st.memory_filter, crate::settings::MemoryFilter::All);
        assert!(st.entries.iter().any(|e| e.name == "episodes/ep-1.md"));
        assert!(!st.entries.iter().any(|e| e.name == "old-note.md"));
        assert_eq!(f.app.msg.as_ref().map(|m| m.text.as_str()), Some("memory filter: all (+episodes)"));
    }

    f.app.on_key(ch('f'));
    {
        let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!() };
        assert_eq!(st.memory_filter, crate::settings::MemoryFilter::Team);
        assert_eq!(f.app.msg.as_ref().map(|m| m.text.as_str()), Some("memory filter: team"));
    }

    f.app.on_key(ch('f'));
    {
        let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!() };
        assert_eq!(st.memory_filter, crate::settings::MemoryFilter::Stale);
        let names: Vec<&str> = st.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["old-note.md"]);
        assert_eq!(f.app.msg.as_ref().map(|m| m.text.as_str()), Some("memory filter: stale/archived"));
    }

    f.app.on_key(ch('f'));
    let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!() };
    assert_eq!(st.memory_filter, crate::settings::MemoryFilter::Curated);
}

#[test]
fn memory_tab_p_toggles_pinned_on_disk_and_ui() {
    let mut f = fx();
    seed_memory_notes(&f);
    open_memory_tab(&mut f.app);
    f.app.on_key(code(KeyCode::Down)); // gotchas/clippy.md
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("p Unpin"), "{out}");

    f.app.on_key(ch('p'));
    let clippy_path = f.app.ctx.paths.memory_dir().join("gotchas/clippy.md");
    let raw = std::fs::read_to_string(&clippy_path).unwrap();
    assert!(raw.contains("pinned: false"), "{raw}");
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("p Pin") && out.contains("100%"), "{out}");

    f.app.on_key(ch('p'));
    let raw = std::fs::read_to_string(&clippy_path).unwrap();
    assert!(raw.contains("pinned: true"), "{raw}");
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("p Unpin"), "{out}");
}

#[test]
fn memory_tab_x_archives_and_restores_note() {
    let mut f = fx();
    seed_memory_notes(&f);
    open_memory_tab(&mut f.app);
    f.app.on_key(code(KeyCode::Down)); // gotchas/clippy.md
    f.app.on_key(ch('x'));
    let clippy_path = f.app.ctx.paths.memory_dir().join("gotchas/clippy.md");
    assert!(std::fs::read_to_string(&clippy_path).unwrap().contains("status: archived"));
    {
        let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!() };
        assert!(!st.entries.iter().any(|e| e.name == "gotchas/clippy.md"));
    }

    // Switch to Stale (Curated -> All -> Team -> Stale) and restore it.
    f.app.on_key(ch('f'));
    f.app.on_key(ch('f'));
    f.app.on_key(ch('f'));
    {
        let Some(Dialog::Settings(st)) = &mut f.app.dialog else { panic!() };
        st.sel = st.entries.iter().position(|e| e.name == "gotchas/clippy.md").unwrap();
    }
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("x Restore") && out.contains("archived · press x to restore"), "{out}");
    f.app.on_key(ch('x'));
    assert!(std::fs::read_to_string(&clippy_path).unwrap().contains("status: active"));

    f.app.on_key(ch('f'));
    let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!() };
    assert!(st.entries.iter().any(|e| e.name == "gotchas/clippy.md"));
}

#[test]
fn memory_tab_shift_p_promotes_episode_to_curated() {
    let mut f = fx();
    seed_memory_notes(&f);
    open_memory_tab(&mut f.app);
    // Curated note flashes message instead of promoting.
    f.app.on_key(ch('P'));
    assert_eq!(f.app.msg.as_ref().map(|m| m.text.as_str()), Some("already in curated memory"));

    // Switch to All, select episode, press P.
    f.app.on_key(ch('f'));
    {
        let Some(Dialog::Settings(st)) = &mut f.app.dialog else { panic!() };
        st.sel = st.entries.iter().position(|e| e.name == "episodes/ep-1.md").unwrap();
    }
    f.app.on_key(ch('P'));
    let msg = f.app.msg.as_ref().map(|m| m.text.clone()).unwrap_or_default();
    assert!(msg.starts_with("promoted to "), "{msg}");
    let promoted_rel = msg.strip_prefix("promoted to ").unwrap();
    assert!(f.app.ctx.paths.memory_dir().join(promoted_rel).is_file());
    let ep_raw = std::fs::read_to_string(f.app.ctx.paths.effective_episodes_dir(&f.app.ctx.cfg).join("ep-1.md")).unwrap();
    assert!(ep_raw.contains("status: archived"), "{ep_raw}");
    let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!() };
    assert!(st.entries.iter().any(|e| e.name == promoted_rel));
}

#[test]
fn usage_dialog_opens_switches_tabs_and_renders_responsive() {
    let mut f = fx();
    f.app.on_key(ch('u'));
    assert!(matches!(f.app.dialog, Some(Dialog::Usage(_))));
    let wide = render(&mut f.app, 120, 30);
    assert!(wide.contains("Usage") && wide.contains("Overview") && wide.contains("Claude"), "{wide}");

    // Switch to Claude tab and check detail rendering.
    f.app.on_key(code(KeyCode::Right));
    let claude = render(&mut f.app, 120, 30);
    assert!(claude.contains("Last 7 days") && claude.contains("Home:"), "{claude}");

    // Compact sizes must not panic or clip chrome.
    f.app.on_key(ch('1'));
    let narrow = render(&mut f.app, 60, 16);
    assert!(narrow.contains("Usage"), "{narrow}");
    let strip = render(&mut f.app, 160, 8);
    assert!(strip.contains("Usage"), "{strip}");

    f.app.on_key(code(KeyCode::Esc));
    assert!(f.app.dialog.is_none());
}

#[test]
fn settings_keys_tab_rebinds_and_resets_keybinding() {
    let mut f = fx();
    f.app.on_key(ch(','));
    loop {
        if matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Keys) {
            break;
        }
        f.app.on_key(code(KeyCode::Right));
    }
    // Select "Usage & quotas" and rebind from 'u' to 'U'.
    {
        let Some(Dialog::Settings(st)) = &mut f.app.dialog else { panic!() };
        st.sel = st.entries.iter().position(|e| e.name == "Usage & quotas").unwrap();
    }
    f.app.on_key(code(KeyCode::Enter));
    let capture_ui = render(&mut f.app, 120, 30);
    assert!(capture_ui.contains("Press new key for Usage & quotas"), "{capture_ui}");

    // Conflict with 'n' (New session) is rejected.
    f.app.on_key(ch('n'));
    assert!(f.app.msg.as_ref().is_some_and(|m| m.err && m.text.contains("already bound")));
    assert_eq!(f.app.ctx.cfg.keys.get(crate::config::KeyAction::Usage), "u");

    // Rebind to 'U' succeeds, writes config.toml, and works from the main list.
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(ch('U'));
    assert_eq!(f.app.ctx.cfg.keys.get(crate::config::KeyAction::Usage), "U");
    let raw = std::fs::read_to_string(f.app.ctx.paths.config_dir.join("config.toml")).unwrap();
    assert!(raw.contains("usage = \"U\""), "{raw}");

    // Close settings, verify old 'u' no longer opens Usage, new 'U' does.
    f.app.on_key(code(KeyCode::Esc));
    f.app.on_key(ch('u'));
    assert!(f.app.dialog.is_none());
    f.app.on_key(ch('U'));
    assert!(matches!(f.app.dialog, Some(Dialog::Usage(_))));
    f.app.on_key(code(KeyCode::Esc));

    // Reopen Keys tab and reset 'Usage & quotas' with 'x'.
    f.app.on_key(ch(','));
    loop {
        if matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Keys) {
            break;
        }
        f.app.on_key(code(KeyCode::Right));
    }
    {
        let Some(Dialog::Settings(st)) = &mut f.app.dialog else { panic!() };
        st.sel = st.entries.iter().position(|e| e.name == "Usage & quotas").unwrap();
    }
    f.app.on_key(ch('x'));
    assert_eq!(f.app.ctx.cfg.keys.get(crate::config::KeyAction::Usage), "u");
}

#[test]
fn memory_tab_team_filter_lists_and_previews_cached_notes() {
    let mut f = fx();
    seed_memory_notes(&f);
    crate::workspace::cache_remote_note(
        &f.app.ctx.store,
        "acme-team",
        &crate::workspace::RemoteNoteRecord {
            id: "note-rule-1".into(),
            workspace_id: "acme-team".into(),
            title: "Use WAL mode".into(),
            description: "Always enable SQLite WAL".into(),
            body: "SQLite databases must enable WAL mode at open time.".into(),
            kind: "rule".into(),
            topics: vec!["sqlite".into()],
            tags: vec!["db".into()],
            projects: vec!["frag".into()],
            status: "active".into(),
            author: "alice".into(),
            confirmations: 2,
            version: 1,
            supersedes: Vec::new(),
            verified_at: Some("2026-12-08T10:00:00Z".into()),
            created_at: "2026-12-08T10:00:00Z".into(),
            updated_at: "2026-12-08T10:00:00Z".into(),
        },
    )
    .unwrap();

    open_memory_tab(&mut f.app);
    f.app.on_key(ch('f')); // All
    f.app.on_key(ch('f')); // Team
    {
        let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!() };
        assert_eq!(st.memory_filter, crate::settings::MemoryFilter::Team);
        assert_eq!(st.entries.len(), 1);
        assert_eq!(st.entries[0].name, "Use WAL mode");
        assert!(st.entries[0].path.is_none());
        assert!(st.entries[0].detail.starts_with("[ws:acme-team] [RULE]"), "{}", st.entries[0].detail);
        assert!(st.entries[0].detail.contains("★"), "{}", st.entries[0].detail);
    }

    // Enter must not launch $EDITOR on a remote-cached note without a local file.
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
    assert!(f.app.msg.as_ref().is_some_and(|m| m.text.contains("read-only")));

    let wide = render(&mut f.app, 120, 30);
    assert!(wide.contains("Filter: team"), "{wide}");
    assert!(wide.contains("[ws:acme-team] [RULE]"), "{wide}");
    assert!(wide.contains("workspace: acme-team"), "{wide}");
    assert!(wide.contains("SQLite databases must enable WAL mode"), "{wide}");

    let compact = render(&mut f.app, 60, 16);
    assert!(compact.contains("Use WAL mode"), "{compact}");
}

#[test]
fn memory_tab_publish_without_rw_workspace_flashes_message() {
    let mut f = fx();
    seed_memory_notes(&f);
    open_memory_tab(&mut f.app);

    // 1. No remote workspaces configured.
    f.app.on_key(ch('S'));
    assert!(matches!(f.app.dialog, Some(Dialog::Settings(_))));
    assert_eq!(
        f.app.msg.as_ref().map(|m| m.text.as_str()),
        Some("no rw team workspace configured (run `frag workspace join`)")
    );

    // 2. Only a read-only (ro) workspace configured.
    f.app.ctx.cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
        name: "ro-team".into(),
        url: "https://hub.example.com".into(),
        role: "ro".into(),
        ..Default::default()
    });
    f.app.msg = None;
    f.app.on_key(ch('S'));
    assert!(matches!(f.app.dialog, Some(Dialog::Settings(_))));
    assert_eq!(
        f.app.msg.as_ref().map(|m| m.text.as_str()),
        Some("no rw team workspace configured (run `frag workspace join`)")
    );
}

#[test]
fn memory_tab_publish_dialog_gate1_secret_warning_and_responsive_render() {
    let mut f = fx();
    seed_memory_notes(&f);
    // Write a personal note containing an Anthropic-style secret so Gate 1 triggers.
    let secret_note = f.app.ctx.paths.memory_dir().join("gotchas/api-leak.md");
    std::fs::write(
        &secret_note,
        "---\nid: mem_secret\nname: Key Leak\ndescription: Contains secret\nkind: gotcha\nscope: project:frag\ntopics: [auth]\n---\n\nToken: sk-ant-api03-testsecretkeyvalue1234567890abcdef\n",
    )
    .unwrap();
    f.app.ctx.cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
        name: "eng-team".into(),
        url: "https://hub.example.com".into(),
        role: "rw".into(),
        ..Default::default()
    });
    f.app.ctx.cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
        name: "ops-admin".into(),
        url: "https://hub.example.com".into(),
        role: "admin".into(),
        ..Default::default()
    });

    open_memory_tab(&mut f.app);
    // Hints on Memory tab show S Publish and R Sync when writable/remote workspaces exist.
    let settings_wide = render(&mut f.app, 120, 30);
    assert!(settings_wide.contains("S Publish") && settings_wide.contains("R Sync"), "{settings_wide}");

    {
        let Some(Dialog::Settings(st)) = &mut f.app.dialog else { panic!() };
        st.sel = st.entries.iter().position(|e| e.name == "gotchas/api-leak.md").unwrap();
    }
    f.app.on_key(ch('S'));
    {
        let Some(Dialog::Publish(p)) = &f.app.dialog else { panic!("expected Publish dialog") };
        assert_eq!(p.selected_workspace(), "eng-team");
        assert!(!p.scan.clean);
        assert!(!p.redact);
        assert!(p.scan.findings_summary.is_some());
    }

    // Strict Gate 1 warning renders cleanly at 120x30, 60x16, and 160x8.
    for (w, h) in [(120u16, 30u16), (60, 16), (160, 8)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("Publish to team workspace"), "{w}x{h}:\n{out}");
        assert!(out.contains("Gate 1 BLOCKED"), "{w}x{h}:\n{out}");
        assert!(!out.contains("sk-ant-api03"), "{w}x{h} must never expose raw secret:\n{out}");
    }

    let Some(Dialog::Publish(p)) = &mut f.app.dialog else { panic!() };
    let original = p.topics_input.clone();
    p.topics_input.set(&format!("{}ending", "a".repeat(120)));
    p.field = 0;
    let at = locate(&mut f.app, "ending");
    click(&mut f.app, at);
    let Some(Dialog::Publish(p)) = &mut f.app.dialog else { panic!() };
    assert_eq!(p.topics_input.before_cursor().len(), 120);
    p.topics_input = original;
    p.field = 0;

    // Cycle workspace with Right arrow, then toggle --redact with 'x'.
    f.app.on_key(code(KeyCode::Right));
    f.app.on_key(ch('x'));
    {
        let Some(Dialog::Publish(p)) = &f.app.dialog else { panic!() };
        assert_eq!(p.selected_workspace(), "ops-admin");
        assert!(p.redact);
    }
    let redacted_out = render(&mut f.app, 120, 30);
    assert!(redacted_out.contains("REDACTED") && redacted_out.contains("ops-admin"), "{redacted_out}");

    // Esc returns to Settings -> Memory.
    f.app.on_key(code(KeyCode::Esc));
    let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!("expected Settings dialog") };
    assert_eq!(st.tab, crate::settings::Tab::Memory);
}

fn add_remote_ws(app: &mut App, name: &str, url: &str, role: &str) {
    app.ctx.cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
        name: name.into(),
        url: url.into(),
        role: role.into(),
        auto_publish: crate::config::AutoPublishMode::Live,
        allow_insecure_http: url.starts_with("http://"),
        ..Default::default()
    });
}

#[allow(clippy::too_many_arguments)]
fn seed_remote_session_cache(
    store: &Store,
    ws: &str,
    id: &str,
    title: &str,
    access_mode: &str,
    shared_by: &str,
    locked_by: Option<&str>,
    lock_expires_at: Option<i64>,
    turns: Vec<crate::workspace::RemoteSessionTurn>,
) {
    let row = crate::store::SharedSessionCacheRow {
        id: id.into(),
        workspace: ws.into(),
        title: title.into(),
        summary: format!("Summary of {title}"),
        topics_json: "[\"rust\"]".into(),
        shared_by: shared_by.into(),
        access_mode: access_mode.into(),
        locked_by: locked_by.map(str::to_string),
        lock_expires_at,
        version: 1,
        turns_json: serde_json::to_string(&turns).unwrap(),
        tools_included: false,
        updated_at: crate::model::now_ms(),
    };
    store.upsert_shared_session_cache(&row).unwrap();
}

#[test]
fn workspace_switcher_cycles_and_filters_sessions_without_mutating_config() {
    let mut f = fx();
    let cfg_path = f.app.ctx.paths.config_dir.join("config.toml");
    std::fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    let original_cfg = "# keep intact\n[workspaces]\nactive = \"personal\"\n";
    std::fs::write(&cfg_path, original_cfg).unwrap();

    // Without remote workspaces, 'w' flashes a helpful toast.
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "personal");
    assert!(f.app.msg.as_ref().is_some_and(|m| m.text.contains("no remote workspaces")));

    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");
    let ws_local_seg = seg(
        &f.app.ctx.store,
        AgentKind::Claude,
        "ws-local-1",
        "/nonexistent/ws-local-1.jsonl",
        "/work/team",
        "Team local task",
        vec![item("1", ItemKind::User, "build team api", true), item("2", ItemKind::Assistant, "working on it", false)],
    );
    let ws_sid = f.app.ctx.store.create_session_in("Team local task", "/work/team", "frag", "frag-team", "rw").unwrap();
    f.app.ctx.store.attach_segment(&ws_local_seg, &ws_sid).unwrap();
    seed_remote_session_cache(
        &f.app.ctx.store,
        "frag-team",
        "snap-remote-1",
        "Teammate shared session",
        "rw",
        "alice",
        Some("alice"),
        Some(crate::model::now_ms() + 600_000),
        vec![crate::workspace::RemoteSessionTurn {
            role: "user".into(),
            text: "check postgres migration".into(),
            ts: None,
        }],
    );
    f.app.reload();

    // Personal view shows only the 2 personal sessions and renders workspace pills.
    assert_eq!(f.app.workspace, "personal");
    assert_eq!(f.app.workspace_names(), vec!["personal", "frag-team"]);
    assert!(f.app.active_remote_workspace().is_none());
    assert_eq!(f.app.sessions.len(), 2);
    assert_eq!(f.app.counts[0], 2);
    let personal_out = render(&mut f.app, 120, 24);
    assert!(personal_out.contains("[Personal]") && personal_out.contains("[frag-team]"), "{personal_out}");
    assert!(!personal_out.contains("Team local task") && !personal_out.contains("Teammate shared session"), "{personal_out}");

    // 'w' cycles to frag-team: local + unpulled remote merged; Active badge counts both (2).
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");
    assert!(f.app.active_remote_workspace().is_some());
    assert_eq!(f.app.list_rows.len(), 2);
    assert_eq!(f.app.counts[0], 2);
    let team_out = render(&mut f.app, 120, 24);
    assert!(team_out.contains("Team local task") && team_out.contains("Teammate shared session"), "{team_out}");
    assert!(team_out.contains("@alice") && team_out.contains("MODE") && team_out.contains("LOCK"), "{team_out}");
    assert!(!team_out.contains("Fix the pelican bug"), "{team_out}");

    // 'w' cycles back to personal; config.toml on disk was never mutated.
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "personal");
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), original_cfg);
}

#[test]
fn n_opens_the_crew_dialog_in_personal_and_only_hints_in_a_team_workspace() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");
    f.app.reload();
    f.app.on_key(ch('n'));
    assert!(matches!(f.app.dialog, Some(Dialog::CrewNew(_))));
    f.app.on_key(code(KeyCode::Esc));
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");
    f.app.on_key(ch('n'));
    assert!(f.app.dialog.is_none() && f.app.pending.is_none());
    assert!(f.app.msg.as_ref().is_some_and(|m| m.text.contains("crews live in Personal")), "{:?}", f.app.msg.as_ref().map(|m| &m.text));
}

#[test]
fn workspace_search_isolates_to_active_workspace() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");

    // Add obsidian match in personal and in frag-team (local + unpulled remote).
    let p_seg = seg(
        &f.app.ctx.store,
        AgentKind::Claude,
        "p-obs",
        "/nonexistent/p-obs.jsonl",
        "/work/alpha",
        "Personal obsidian",
        vec![item("1", ItemKind::User, "obsidian-personal note", true), item("2", ItemKind::Assistant, "ok", false)],
    );
    f.app.ctx.store.ensure_session_for_segment(&p_seg).unwrap();

    let w_seg = seg(
        &f.app.ctx.store,
        AgentKind::Claude,
        "w-obs",
        "/nonexistent/w-obs.jsonl",
        "/work/team",
        "Team obsidian local",
        vec![item("1", ItemKind::User, "obsidian-team-local guide", true), item("2", ItemKind::Assistant, "done", false)],
    );
    let w_sid = f.app.ctx.store.create_session_in("Team obsidian local", "/work/team", "frag", "frag-team", "rw").unwrap();
    f.app.ctx.store.attach_segment(&w_seg, &w_sid).unwrap();

    seed_remote_session_cache(
        &f.app.ctx.store,
        "frag-team",
        "snap-obs-remote",
        "Remote obsidian thread",
        "ro",
        "bob",
        None,
        None,
        vec![
            crate::workspace::RemoteSessionTurn { role: "user".into(), text: "check obsidian-remote-turn".into(), ts: None },
            crate::workspace::RemoteSessionTurn { role: "assistant".into(), text: "verified".into(), ts: None },
        ],
    );
    f.app.reload();

    // Search in Personal: sees ONLY personal match.
    f.app.on_key(ch('/'));
    type_str(&mut f.app, "obsidian");
    let personal_search = render(&mut f.app, 120, 24);
    assert!(personal_search.contains("Personal obsidian"), "{personal_search}");
    assert!(!personal_search.contains("Team obsidian local") && !personal_search.contains("Remote obsidian thread"), "{personal_search}");
    f.app.on_key(code(KeyCode::Esc));

    // Switch to frag-team and search: excludes personal, includes both local team + [remote] unpulled hit.
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");
    f.app.on_key(ch('/'));
    type_str(&mut f.app, "obsidian");
    let team_search = render(&mut f.app, 120, 24);
    assert!(team_search.contains("Team obsidian local"), "{team_search}");
    assert!(team_search.contains("Remote obsidian thread") && team_search.contains("[remote]"), "{team_search}");
    assert!(!team_search.contains("Personal obsidian"), "{team_search}");

    // Tab on the remote hit opens read-only remote Detail preview.
    let remote_idx = f.app.search.as_ref().unwrap().hits.iter().position(|h| h.session_id.starts_with("remote:")).unwrap();
    f.app.search.as_mut().unwrap().sel = remote_idx;
    f.app.on_key(code(KeyCode::Tab));
    let Screen::Detail(d) = &f.app.screen else { panic!("expected remote detail") };
    assert!(d.remote_snap.is_some());
    let detail_out = render(&mut f.app, 120, 24);
    assert!(detail_out.contains("obsidian-remote-turn"), "{detail_out}");
}

#[test]
fn share_key_opens_secret_blocked_recovery_and_enables_redact() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");

    // 1. Secret-blocked session in frag-team -> p opens Recovery mode -> redact-on-push.
    let s1_seg = seg(
        &f.app.ctx.store,
        AgentKind::Claude,
        "sb-1",
        "/nonexistent/sb-1.jsonl",
        "/work/team",
        "Blocked team session",
        vec![item("1", ItemKind::User, "hello", true), item("2", ItemKind::Assistant, "ok", false)],
    );
    let s1 = f.app.ctx.store.create_session_in("Blocked team session", "/work/team", "frag", "frag-team", "rw").unwrap();
    f.app.ctx.store.attach_segment(&s1_seg, &s1).unwrap();
    f.app.ctx.store.set_session_sync_status(&s1, "secret_blocked").unwrap();

    // 2. Second secret-blocked session -> p opens Recovery mode -> downgrade to private.
    let s2_seg = seg(
        &f.app.ctx.store,
        AgentKind::Claude,
        "sb-2",
        "/nonexistent/sb-2.jsonl",
        "/work/team",
        "Downgrade team session",
        vec![item("1", ItemKind::User, "hi", true), item("2", ItemKind::Assistant, "ok", false)],
    );
    let s2 = f.app.ctx.store.create_session_in("Downgrade team session", "/work/team", "frag", "frag-team", "rw").unwrap();
    f.app.ctx.store.attach_segment(&s2_seg, &s2).unwrap();
    f.app.ctx.store.set_session_sync_status(&s2, "secret_blocked").unwrap();

    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");
    let pos1 = f.app.list_rows.iter().position(|r| matches!(r, ListRow::Local { session, .. } if session.id == s1)).unwrap();
    f.app.sel = pos1;

    let list_out = render(&mut f.app, 120, 24);
    assert!(list_out.contains("[secret blocked]") && list_out.contains("p Recover"), "{list_out}");

    f.app.on_key(ch('p'));
    assert!(matches!(
        &f.app.dialog,
        Some(Dialog::ShareSession(ShareSessionForm { kind: ShareSessionMode::Recovery { .. }, .. }))
    ));
    let rec_out = render(&mut f.app, 100, 24);
    assert!(rec_out.contains("Enable redact-on-push") && rec_out.contains("Downgrade session to private"), "{rec_out}");

    // Option 0: Enable redact-on-push & retry sync.
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.dialog.is_none());
    let row1 = f.app.ctx.store.session(&s1).unwrap();
    assert!(row1.redact_on_push);
    assert_eq!(row1.sync_status, "");

    // Option 1 on s2: Downgrade to private.
    let pos2 = f.app.list_rows.iter().position(|r| matches!(r, ListRow::Local { session, .. } if session.id == s2)).unwrap();
    f.app.sel = pos2;
    f.app.on_key(ch('p'));
    f.app.on_key(code(KeyCode::Down));
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.dialog.is_none());
    let row2 = f.app.ctx.store.session(&s2).unwrap();
    assert_eq!(row2.share_mode, "private");
    assert_eq!(row2.remote_snap_id, None);
    assert_eq!(row2.sync_status, "");
    assert_eq!(f.app.msg.as_ref().map(|m| m.text.as_str()), Some("session downgraded to private"));

    // 3. Share mode on a private session with a secret: Gate 1 blocks until 'x' enables redact.
    f.app.on_key(ch('w')); // back to personal
    let priv_seg = seg(
        &f.app.ctx.store,
        AgentKind::Claude,
        "priv-sec",
        "/nonexistent/priv-sec.jsonl",
        "/work/alpha",
        "Private secret session",
        vec![
            item("1", ItemKind::User, "use sk-ant-api03-testsecretkeyvalue1234567890abcdef", true),
            item("2", ItemKind::Assistant, "ok", false),
        ],
    );
    let priv_sid = f.app.ctx.store.ensure_session_for_segment(&priv_seg).unwrap();
    f.app.reload();
    f.app.sel = f.app.sessions.iter().position(|s| s.id == priv_sid).unwrap();
    f.app.on_key(ch('p'));
    let share_out = render(&mut f.app, 100, 24);
    assert!(share_out.contains("Gate 1 BLOCKED") && share_out.contains("Workspace") && share_out.contains("Mode"), "{share_out}");
    assert!(!share_out.contains("sk-ant-api03"), "{share_out}");
    f.app.on_key(ch('x'));
    let redacted_out = render(&mut f.app, 100, 24);
    assert!(redacted_out.contains("REDACTED"), "{redacted_out}");
}

#[test]
fn enter_on_unpulled_rw_remote_session_opens_pull_picker() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");
    seed_remote_session_cache(
        &f.app.ctx.store,
        "frag-team",
        "snap-rw-open",
        "Shared RW feature",
        "rw",
        "alice",
        None,
        None,
        vec![crate::workspace::RemoteSessionTurn { role: "user".into(), text: "implement cache".into(), ts: None }],
    );
    f.app.on_key(ch('w'));
    assert_eq!(f.app.list_rows.len(), 1);
    f.app.on_key(code(KeyCode::Enter));
    let Some(Dialog::PullRemote(p)) = &f.app.dialog else { panic!("expected PullRemote dialog") };
    assert_eq!(p.snap.id, "snap-rw-open");
    assert!(p.acquire_rw_lock);
    assert!(!p.share_as_private);
    assert_eq!(p.cwd.text(), "/work/alpha");
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("Pull shared session") && out.contains("Agent") && out.contains("Folder"), "{out}");
    let Some(Dialog::PullRemote(p)) = &mut f.app.dialog else { panic!() };
    p.field = 0;
    p.cwd.set(&format!("{}ending", "a".repeat(120)));
    let at = locate(&mut f.app, "ending");
    click(&mut f.app, at);
    let Some(Dialog::PullRemote(p)) = &f.app.dialog else { panic!() };
    assert_eq!(p.cwd.before_cursor().len(), 120);
}

#[test]
fn enter_on_ro_remote_session_opens_readonly_preview() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");
    seed_remote_session_cache(
        &f.app.ctx.store,
        "frag-team",
        "snap-ro-open",
        "Shared RO runbook",
        "ro",
        "alice",
        None,
        None,
        vec![
            crate::workspace::RemoteSessionTurn { role: "user".into(), text: "how to deploy".into(), ts: None },
            crate::workspace::RemoteSessionTurn { role: "assistant".into(), text: "run systemctl restart".into(), ts: None },
        ],
    );
    seed_remote_session_cache(
        &f.app.ctx.store,
        "frag-team",
        "snap-rw-locked",
        "Locked RW session",
        "rw",
        "bob",
        Some("bob"),
        Some(crate::model::now_ms() + 600_000),
        vec![crate::workspace::RemoteSessionTurn { role: "user".into(), text: "locked turn".into(), ts: None }],
    );
    f.app.on_key(ch('w'));

    // 1. RO remote session -> opens read-only Detail preview with cached turns and 'f' fork.
    let ro_idx = f.app.list_rows.iter().position(|r| matches!(r, ListRow::Remote(s) if s.id == "snap-ro-open")).unwrap();
    f.app.sel = ro_idx;
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(f.app.screen, Screen::Detail(_)));
    let ro_detail = render(&mut f.app, 120, 24);
    assert!(ro_detail.contains("how to deploy") && ro_detail.contains("run systemctl restart"), "{ro_detail}");
    assert!(ro_detail.contains("read-only") && ro_detail.contains("Fork"), "{ro_detail}");

    // 'f' opens PullRemote configured for a private local fork.
    f.app.on_key(ch('f'));
    let Some(Dialog::PullRemote(fork)) = &f.app.dialog else { panic!("expected PullRemote fork dialog") };
    assert!(!fork.acquire_rw_lock);
    assert!(fork.share_as_private);
    f.app.on_key(code(KeyCode::Esc));
    f.app.on_key(code(KeyCode::Esc));

    // 2. RW remote session locked by another actor -> opens read-only Detail preview with lock banner.
    let lk_idx = f.app.list_rows.iter().position(|r| matches!(r, ListRow::Remote(s) if s.id == "snap-rw-locked")).unwrap();
    f.app.sel = lk_idx;
    f.app.on_key(code(KeyCode::Enter));
    let lk_detail = render(&mut f.app, 120, 24);
    assert!(lk_detail.contains("locked by @bob") && lk_detail.contains("read-only"), "{lk_detail}");
}

#[test]
fn settings_workspaces_tab_displays_joined_workspace_and_assets() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");

    // Seed remote note, cached session, workspace runtime state, instructions, and skill metadata.
    crate::workspace::cache_remote_note(
        &f.app.ctx.store,
        "frag-team",
        &crate::workspace::RemoteNoteRecord {
            id: "ws-note-1".into(),
            workspace_id: "frag-team".into(),
            title: "Team invariant".into(),
            description: "Rule description".into(),
            body: "Always verify backups.".into(),
            kind: "rule".into(),
            topics: vec!["ops".into()],
            tags: vec![],
            projects: vec![],
            status: "active".into(),
            author: "alice".into(),
            confirmations: 1,
            version: 1,
            supersedes: Vec::new(),
            verified_at: None,
            created_at: "2026-12-08T10:00:00Z".into(),
            updated_at: "2026-12-08T10:00:00Z".into(),
        },
    )
    .unwrap();
    seed_remote_session_cache(&f.app.ctx.store, "frag-team", "snap-ws-1", "Team sprint", "rw", "alice", None, None, vec![]);

    let ws_dir = f.app.ctx.paths.workspace_dir("frag-team");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(
        crate::workspace::workspace_instructions_path(&f.app.ctx.paths, "frag-team"),
        "Follow team Rust guidelines.\nNever bypass Gate 1.\n",
    )
    .unwrap();
    let meta = crate::workspace::WorkspaceAssetsMeta {
        instructions_version: 2,
        has_instructions: true,
        etag: "etag-1".into(),
        synced_at: crate::model::now_ms(),
        skills: vec![crate::workspace::WorkspaceSkillMeta {
            name: "deploy-check".into(),
            description: "Checks deployment".into(),
            version: 1,
            file_count: 1,
        }],
    };
    std::fs::write(ws_dir.join("assets.json"), serde_json::to_string_pretty(&meta).unwrap()).unwrap();

    // Open Settings and switch to Workspaces tab.
    f.app.on_key(ch(','));
    loop {
        if matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Workspaces) {
            break;
        }
        f.app.on_key(code(KeyCode::Right));
    }
    let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!("expected Settings") };
    assert_eq!(st.entries.len(), 1);
    assert!(matches!(
        &st.entries[0].kind,
        crate::settings::Kind::Workspace {
            name,
            notes_count: 1,
            sessions_count: 1,
            skills_count: 1,
            has_instructions: true,
            ..
        } if name == "frag-team"
    ));

    let out = render(&mut f.app, 120, 30);
    for want in [
        "Workspaces",
        "frag-team",
        "https://hub.example.com",
        "rw",
        "live",
        "deploy-check",
        "Follow team Rust guidelines.",
        "R Sync",
    ] {
        assert!(out.contains(want), "missing '{want}' in:\n{out}");
    }
}

#[test]
fn workspace_tui_renders_cleanly_at_all_sizes() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");
    add_remote_ws(&mut f.app, "ops-team", "https://hub.example.com", "ro");

    let s1_seg = seg(
        &f.app.ctx.store,
        AgentKind::Claude,
        "sz-1",
        "/nonexistent/sz-1.jsonl",
        "/work/team",
        "Secret blocked local",
        vec![item("1", ItemKind::User, "hello", true), item("2", ItemKind::Assistant, "ok", false)],
    );
    let s1 = f.app.ctx.store.create_session_in("Secret blocked local", "/work/team", "frag", "frag-team", "rw").unwrap();
    f.app.ctx.store.attach_segment(&s1_seg, &s1).unwrap();
    f.app.ctx.store.set_session_sync_status(&s1, "secret_blocked").unwrap();
    seed_remote_session_cache(
        &f.app.ctx.store,
        "frag-team",
        "snap-sz-1",
        "Remote locked thread",
        "rw",
        "alice",
        Some("alice"),
        Some(crate::model::now_ms() + 600_000),
        vec![],
    );

    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");
    for (w, h) in [(160u16, 8u16), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("frag-team"), "{w}x{h} must keep active workspace pill:\n{out}");
        assert!(out.contains("enter") && out.contains("Quit"), "{w}x{h}:\n{out}");
        assert!(!out.contains('\x1b'), "{w}x{h}:\n{out}");
    }
    // `n` in a team workspace opens no dialog; it says where crews live.
    f.app.on_key(ch('n'));
    assert!(f.app.dialog.is_none());
    for (w, h) in [(160u16, 8u16), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("crews live"), "{w}x{h}:\n{out}");
    }
    // ShareSession dialog, PullRemote dialog, Divergence dialog also render cleanly at all 4 sizes.

    f.app.sel = f.app.list_rows.iter().position(|r| matches!(r, ListRow::Local { .. })).unwrap();
    f.app.on_key(ch('p'));
    for (w, h) in [(160u16, 8u16), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("Secret detected"), "{w}x{h}:\n{out}");
    }
    f.app.on_key(code(KeyCode::Esc));

    f.app.sel = f.app.list_rows.iter().position(|r| matches!(r, ListRow::Remote(_))).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    for (w, h) in [(160u16, 8u16), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("Pull shared session") || out.contains("Remote locked thread"), "{w}x{h}:\n{out}");
    }
}

struct TestMockServer {
    addr: std::net::SocketAddr,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl TestMockServer {
    fn spawn<F>(mut handler: F) -> Self
    where
        F: FnMut(&str, &str, &str) -> (u16, String) + Send + 'static,
    {
        use std::io::{BufRead, BufReader, Read, Write as _};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_bg = Arc::clone(&done);
        let handle = std::thread::spawn(move || {
            for stream_res in listener.incoming() {
                if done_bg.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = stream_res else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                let mut content_len = 0usize;
                loop {
                    let mut hdr = String::new();
                    if reader.read_line(&mut hdr).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = hdr.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let req_body = if content_len > 0 {
                    let mut buf = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut buf);
                    String::from_utf8_lossy(&buf).into_owned()
                } else {
                    String::new()
                };
                let (status, body) = handler(&method, &path, &req_body);
                let resp = format!(
                    "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        Self { addr, done, handle: Some(handle) }
    }
}

impl Drop for TestMockServer {
    fn drop(&mut self) {
        self.done.store(true, std::sync::atomic::Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = std::net::TcpStream::connect(self.addr);
            let _ = h.join();
        }
    }
}

#[test]
fn workspace_sync_and_divergence_and_share_submit_round_trip() {
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    let mut f = fx();
    let remote_ver = Arc::new(Mutex::new(2i64));
    let rv = Arc::clone(&remote_ver);

    let srv = TestMockServer::spawn(move |method, path, _body| {
        let ver = *rv.lock().unwrap();
        if method == "GET" && path == "/admin/api/workspaces" {
            (200, json!({"workspaces":[{"id":"frag-team","secret_policy":"strict","auto_publish":"live","extra_patterns":[]}]}).to_string())
        } else if method == "GET" && path.starts_with("/v1/workspaces/frag-team/notes") {
            (200, json!({
                "notes": [{
                    "id": "note-sync-1",
                    "workspace_id": "frag-team",
                    "title": "Synced note",
                    "description": "From mock hub",
                    "body": "Body text",
                    "kind": "fact",
                    "topics": ["ops"],
                    "tags": [],
                    "projects": [],
                    "status": "active",
                    "author": "alice",
                    "confirmations": 1,
                    "version": 1,
                    "supersedes": [],
                    "verified_at": null,
                    "created_at": "2026-12-09T10:00:00Z",
                    "updated_at": "2026-12-09T10:00:00Z"
                }],
                "cursor": "2026-12-09T10:00:00Z"
            }).to_string())
        } else if method == "GET" && path == "/v1/workspaces/frag-team/sessions" {
            (200, json!({"sessions": [{
                "id": "snap-div-1",
                "workspace_id": "frag-team",
                "title": "Diverged thread",
                "summary": "Summary",
                "topics": [],
                "shared_by": "bob",
                "access_mode": "rw",
                "locked_by": null,
                "lock_expires_at": null,
                "version": ver,
                "turn_count": 1,
                "tools_included": false,
                "created_at": "2026-12-09T10:00:00Z",
                "updated_at": "2026-12-09T10:00:00Z"
            }]}).to_string())
        } else if method == "GET" && path == "/v1/workspaces/frag-team/sessions/snap-div-1" {
            (200, json!({
                "id": "snap-div-1",
                "workspace_id": "frag-team",
                "title": "Diverged thread",
                "summary": "Summary",
                "topics": [],
                "shared_by": "bob",
                "access_mode": "rw",
                "locked_by": null,
                "lock_expires_at": null,
                "version": ver,
                "turns": [{"role":"user","text":"remote turn"}],
                "tools_included": false,
                "created_at": "2026-12-09T10:00:00Z",
                "updated_at": "2026-12-09T10:00:00Z"
            }).to_string())
        } else if method == "GET" && path == "/v1/workspaces/frag-team/assets" {
            (200, json!({
                "instructions": {"workspace_id":"frag-team","content":"Team synced rules","version":1,"updated_by":"admin","updated_at":"2026-12-09T10:00:00Z"},
                "skills": [],
                "etag": "\"etag-1\""
            }).to_string())
        } else if method == "POST" && path == "/v1/workspaces/frag-team/sessions/snap-div-1/lock" {
            (200, json!({"lock_token":"lk1","locked_by":"alice","lock_expires_at":"2099-12-09T12:00:00Z","version":ver}).to_string())
        } else if method == "POST" && path == "/v1/workspaces/frag-team/sessions" {
            (200, json!({
                "id": "snap-new-1",
                "workspace_id": "frag-team",
                "title": "Fix the pelican bug",
                "summary": "Fix the pelican bug (2 turns)",
                "topics": [],
                "shared_by": "alice",
                "access_mode": "rw",
                "locked_by": "alice",
                "lock_expires_at": "2099-12-09T12:00:00Z",
                "version": 1,
                "turns": [{"role":"user","text":"find the pelican bug"}],
                "tools_included": false,
                "created_at": "2026-12-09T10:00:00Z",
                "updated_at": "2026-12-09T10:00:00Z"
            }).to_string())
        } else if method == "POST" && path == "/v1/workspaces/frag-team/sessions/snap-new-1/lock" {
            (200, json!({"lock_token":"lk2","locked_by":"alice","lock_expires_at":"2099-12-09T12:00:00Z","version":1}).to_string())
        } else if method == "POST" && path == "/v1/workspaces/frag-team/sessions/snap-div-1/unlock" {
            (200, r#"{"ok":true}"#.into())
        } else {
            (404, "{}".into())
        }
    });

    let ws_url = format!("http://{}", srv.addr);
    add_remote_ws(&mut f.app, "frag-team", &ws_url, "rw");
    crate::config::save_workspace_token(&f.app.ctx.paths, "frag-team", "frag_ws_testtoken1234567890").unwrap();

    // 1. Settings -> Workspaces tab -> 'R' syncs workspace and updates counts + toast.
    f.app.on_key(ch(','));
    loop {
        if matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Workspaces) {
            break;
        }
        f.app.on_key(code(KeyCode::Right));
    }
    f.app.on_key(ch('R'));
    assert!(f.app.msg.as_ref().is_some_and(|m| m.text.contains("synced frag-team: 1 note(s), 1 session(s)")), "{:?}", f.app.msg.as_ref().map(|m| &m.text));
    f.app.on_key(code(KeyCode::Esc));

    // 2. Share a personal session via 'p' -> Share mode -> Enter moves it to frag-team and pushes snapshot.
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.on_key(ch('p'));
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.dialog.is_none());
    let shared_row = f.app.ctx.store.session(&f.claude_sid).unwrap();
    assert_eq!(shared_row.workspace, "frag-team");
    assert_eq!(shared_row.share_mode, "rw");
    assert_eq!(shared_row.remote_snap_id.as_deref(), Some("snap-new-1"));

    // 3. Switch to frag-team, create a local diverged rw session linked to snap-div-1 (remote v2 > local v1, unsynced local item).
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");
    let div_seg = seg(
        &f.app.ctx.store,
        AgentKind::Claude,
        "div-seg-1",
        "/nonexistent/div-seg-1.jsonl",
        &f.dir.path().to_string_lossy(),
        "Diverged thread",
        vec![item("1", ItemKind::User, "local change", true), item("2", ItemKind::Assistant, "ok", false)],
    );
    let div_sid = f.app.ctx.store.create_session_in("Diverged thread", &f.dir.path().to_string_lossy(), "frag", "frag-team", "rw").unwrap();
    f.app.ctx.store.attach_segment(&div_seg, &div_sid).unwrap();
    f.app.ctx.store.set_session_workspace_sync(&div_sid, "rw", Some("snap-div-1"), 1, 0).unwrap();
    f.app.reload();

    f.app.sel = f.app.list_rows.iter().position(|r| matches!(r, ListRow::Local { session, .. } if session.id == div_sid)).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&f.app.dialog, Some(Dialog::Divergence(_))));
    let div_out = render(&mut f.app, 100, 24);
    assert!(div_out.contains("Session diverged") && div_out.contains("Pull latest remote") && div_out.contains("Keep local as private fork"), "{div_out}");

    // Choose option 1 ("Keep local as private fork") -> downgrades to private, clears snap_id, resumes locally.
    use_file_store(&mut f);
    f.app.on_key(code(KeyCode::Down));
    f.app.on_key(code(KeyCode::Enter));
    confirm_continue(&mut f);
    let forked = f.app.ctx.store.session(&div_sid).unwrap();
    assert_eq!(forked.share_mode, "private");
    assert_eq!(forked.remote_snap_id, None);
    assert!(f.app.pending.is_none());
    assert!(continuing_crew(&f, &div_sid).is_some(), "the private fork continues as a crew");
    f.app.shutdown();

    // 4. PullRemote confirm on unpulled rw session -> pulls into local store and continues it as a crew.
    let mut f2 = fx();
    let ws_url2 = format!("http://{}", srv.addr);
    add_remote_ws(&mut f2.app, "frag-team", &ws_url2, "rw");
    crate::config::save_workspace_token(&f2.app.ctx.paths, "frag-team", "frag_ws_testtoken1234567890").unwrap();
    f2.app.cwd = f2.dir.path().to_string_lossy().into_owned();
    seed_remote_session_cache(
        &f2.app.ctx.store,
        "frag-team",
        "snap-div-1",
        "Diverged thread",
        "rw",
        "bob",
        None,
        None,
        vec![crate::workspace::RemoteSessionTurn { role: "user".into(), text: "remote turn".into(), ts: None }],
    );
    f2.app.on_key(ch('w'));
    f2.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&f2.app.dialog, Some(Dialog::PullRemote(_))));
    use_file_store(&mut f2);
    f2.app.on_key(code(KeyCode::Enter));
    let pulled_row = f2.app.ctx.store.session_by_remote_snap("frag-team", "snap-div-1").unwrap().expect("pulled");
    let pulled_sid = pulled_row.id.clone();
    assert_eq!(pulled_row.remote_snap_id.as_deref(), Some("snap-div-1"));
    // The pulled history has no native transcript file, and the crew continues it.
    assert!(f2.app.ctx.store.session_segments(&pulled_sid).unwrap().iter().all(|s| s.transcript_path.is_empty()));
    confirm_continue(&mut f2);
    assert!(continuing_crew(&f2, &pulled_sid).is_some());
    assert!(f2.app.pending.is_none());
    f2.app.shutdown();
    f2.app.screen = Screen::List;

    // 5. Divergence option 0 ("Pull latest remote & archive local") replaces local with fresh remote session.
    f2.app.ctx.store.insert_items(
        &f2.app.ctx.store.session_segments(&pulled_sid).unwrap()[0].id,
        &[item("local-extra", ItemKind::User, "unsynced local prompt", true)],
    ).unwrap();
    *remote_ver.lock().unwrap() = 3;
    f2.app.reload();
    f2.app.sel = f2.app.list_rows.iter().position(|r| matches!(r, ListRow::Local { session, .. } if session.id == pulled_sid)).unwrap();
    f2.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&f2.app.dialog, Some(Dialog::Divergence(_))));
    f2.app.on_key(code(KeyCode::Enter)); // option 0
    let replaced_sid = f2.app.ctx.store.session_by_remote_snap("frag-team", "snap-div-1").unwrap().expect("replaced").id;
    confirm_continue(&mut f2);
    assert!(continuing_crew(&f2, &replaced_sid).is_some());
    f2.app.shutdown();
    assert_ne!(replaced_sid, pulled_sid);
    assert_eq!(f2.app.ctx.store.session(&pulled_sid).unwrap().status, "archived");
    assert_eq!(f2.app.ctx.store.session(&replaced_sid).unwrap().remote_version, 3);

    // 6. Main list workspace sync via refresh_with_workspace_sync flashes summary.
    f.app.refresh_with_workspace_sync();
    assert!(f.app.msg.as_ref().is_some_and(|m| m.text.contains("synced frag-team:")), "{:?}", f.app.msg.as_ref().map(|m| &m.text));
}

#[test]
fn search_enter_remote_ro_transitions_to_detail_stashes_search_and_esc_returns() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "http://127.0.0.1:9", "rw");
    let long_reply = (1..=25).map(|i| format!("line {i} from remote reply")).collect::<Vec<_>>().join("\n");
    seed_remote_session_cache(
        &f.app.ctx.store,
        "frag-team",
        "snap-ro-detail",
        "Remote RO detail test",
        "ro",
        "alice",
        None,
        None,
        vec![
            crate::workspace::RemoteSessionTurn {
                role: "user".into(),
                text: "check remote logs".into(),
                ts: None,
            },
            crate::workspace::RemoteSessionTurn {
                role: "tool".into(),
                text: "ran rg error_token_xyz".into(),
                ts: None,
            },
            crate::workspace::RemoteSessionTurn {
                role: "assistant".into(),
                text: long_reply,
                ts: None,
            },
        ],
    );
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");

    // Open search, query "remote", press Enter on the ro remote hit.
    f.app.on_key(ch('/'));
    for c in "remote".chars() {
        f.app.on_key(ch(c));
    }
    assert!(f.app.search.as_ref().is_some_and(|s| !s.hits.is_empty()));
    f.app.on_key(code(KeyCode::Enter));

    // Must transition into Screen::Detail cleanly with search stashed in search_back.
    assert!(matches!(f.app.screen, Screen::Detail(_)), "expected Screen::Detail");
    assert!(f.app.search.is_none(), "search must be stashed when opening Detail");
    assert!(f.app.search_back.is_some(), "search_back must keep stashed Search");

    // Tool output hidden by default, visibly revealed on `o`, hidden again on `o`.
    let before_tools = render(&mut f.app, 100, 14);
    assert!(!before_tools.contains("error_token_xyz"), "{before_tools}");
    f.app.on_key(ch('o'));
    let with_tools = render(&mut f.app, 100, 14);
    assert!(with_tools.contains("error_token_xyz"), "{with_tools}");
    f.app.on_key(ch('o'));
    let after_hide = render(&mut f.app, 100, 14);
    assert!(!after_hide.contains("error_token_xyz"), "{after_hide}");

    // `j`/`k` scroll Detail rather than typing into Search.
    f.app.on_key(ch('j'));
    let scrolled = match &f.app.screen {
        Screen::Detail(d) => d.scroll,
        _ => panic!("expected Detail"),
    };
    assert!(scrolled > 0, "expected j to scroll Detail");
    f.app.on_key(ch('k'));
    let back_top = match &f.app.screen {
        Screen::Detail(d) => d.scroll,
        _ => panic!("expected Detail"),
    };
    assert_eq!(back_top, 0);

    // `f` opens private fork PullRemote dialog from Detail; `Esc` closes dialog back to Detail.
    f.app.on_key(ch('f'));
    assert!(matches!(
        &f.app.dialog,
        Some(Dialog::PullRemote(p)) if p.share_as_private && !p.acquire_rw_lock
    ));
    f.app.on_key(code(KeyCode::Esc));
    assert!(f.app.dialog.is_none());
    assert!(matches!(f.app.screen, Screen::Detail(_)));

    // `Esc` from Detail returns cleanly to Search with query preserved.
    f.app.on_key(code(KeyCode::Esc));
    assert!(matches!(f.app.screen, Screen::List));
    assert!(f.app.search.as_ref().is_some_and(|s| s.query.text() == "remote"));
    assert!(f.app.search_back.is_none());
}

#[test]
fn remote_workspace_sort_skips_hidden_columns_and_rw_preview_banner_accurate() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "http://127.0.0.1:9", "rw");
    seed_remote_session_cache(
        &f.app.ctx.store,
        "frag-team",
        "snap-rw-unlocked",
        "Open rw thread",
        "rw",
        "alice",
        None,
        None,
        vec![crate::workspace::RemoteSessionTurn {
            role: "user".into(),
            text: "hello rw".into(),
            ts: None,
        }],
    );
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");
    assert_eq!(f.app.sort.col, SortCol::LastActive);

    // In remote Active view, only visible columns (Session, Agent, LastActive) cycle on `s`.
    let mut seen = Vec::new();
    for _ in 0..4 {
        f.app.on_key(ch('s'));
        seen.push(f.app.sort.col);
    }
    assert_eq!(
        seen,
        vec![SortCol::Session, SortCol::Agent, SortCol::LastActive, SortCol::Session]
    );

    // `v` on unlocked rw remote row shows writable preview hint instead of ro-role error.
    f.app.sel = f
        .app
        .list_rows
        .iter()
        .position(|r| matches!(r, ListRow::Remote(s) if s.id == "snap-rw-unlocked"))
        .unwrap();
    f.app.on_key(ch('v'));
    let banner = match &f.app.screen {
        Screen::Detail(d) => d.read_only_banner.clone().unwrap_or_default(),
        _ => panic!("expected Screen::Detail"),
    };
    assert_eq!(
        banner,
        "remote rw preview — press Enter on list to continue as a crew, or f to fork privately"
    );
}

#[test]
fn pick_scopes_targets_to_active_workspace() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "http://127.0.0.1:9", "rw");

    // Create two local sessions in frag-team (each with a segment) alongside personal sessions from fx().
    let t1 = f.app.ctx.store.create_session_in("Team One", "/w", "frag", "frag-team", "rw").unwrap();
    let seg1 = f
        .app
        .ctx
        .store
        .upsert_segment(&SegmentUpsert {
            agent: AgentKind::Claude,
            native_id: "pick_t1",
            transcript_path: "/pick_t1",
            cwd: "/w",
            meta: &SegmentMeta::default(),
        })
        .unwrap();
    f.app.ctx.store.attach_segment(&seg1, &t1).unwrap();

    let t2 = f.app.ctx.store.create_session_in("Team Two", "/w", "frag", "frag-team", "rw").unwrap();
    let seg2 = f
        .app
        .ctx
        .store
        .upsert_segment(&SegmentUpsert {
            agent: AgentKind::Codex,
            native_id: "pick_t2",
            transcript_path: "/pick_t2",
            cwd: "/w",
            meta: &SegmentMeta::default(),
        })
        .unwrap();
    f.app.ctx.store.attach_segment(&seg2, &t2).unwrap();

    // Switch to frag-team, select t1, press `m` -> Pick targets MUST only contain frag-team sessions.
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");
    f.app.sel = f
        .app
        .list_rows
        .iter()
        .position(|r| matches!(r, ListRow::Local { session, .. } if session.id == t1))
        .unwrap();
    f.app.on_key(ch('m'));
    match &f.app.dialog {
        Some(Dialog::Pick(p)) => {
            assert_eq!(p.targets.len(), 1, "expected only t2 as target, got {:?}", p.targets.iter().map(|s| (&s.id, &s.workspace)).collect::<Vec<_>>());
            assert_eq!(p.targets[0].id, t2);
            assert!(p.targets.iter().all(|s| s.workspace == "frag-team"));
        }
        _ => panic!("expected Dialog::Pick"),
    }

    // Close and switch back to personal -> Pick targets MUST exclude frag-team sessions.
    f.app.on_key(code(KeyCode::Esc));
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "personal");
    f.app.on_key(ch('m'));
    match &f.app.dialog {
        Some(Dialog::Pick(p)) => {
            assert!(!p.targets.is_empty());
            assert!(
                p.targets.iter().all(|s| s.workspace == "personal"),
                "remote sessions leaked into personal Pick: {:?}",
                p.targets.iter().map(|s| (&s.id, &s.workspace)).collect::<Vec<_>>()
            );
        }
        _ => panic!("expected Dialog::Pick in personal"),
    }
}

#[test]
fn secret_blocked_recovery_modal_shows_masked_gate1_findings_or_gate2_fallback() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "http://127.0.0.1:9", "rw");

    // 1. Session with a local Gate 1 secret hit.
    let raw_pat = "ghp_1234567890abcdefghijklmnopqrstuvwxyz";
    let s1 = f.app.ctx.store.create_session_in("Blocked Gate1", "/w", "frag", "frag-team", "rw").unwrap();
    let seg1 = f
        .app
        .ctx
        .store
        .upsert_segment(&SegmentUpsert {
            agent: AgentKind::Claude,
            native_id: "rec_g1",
            transcript_path: "/rec_g1",
            cwd: "/w",
            meta: &SegmentMeta::default(),
        })
        .unwrap();
    f.app
        .ctx
        .store
        .insert_items(
            &seg1,
            &[ParsedItem {
                source_ref: "u1".into(),
                kind: ItemKind::User,
                text: Some(format!("my token is {raw_pat}")),
                tool: None,
                ts: Some(100),
                starts_turn: true,
            }],
        )
        .unwrap();
    f.app.ctx.store.attach_segment(&seg1, &s1).unwrap();
    f.app.ctx.store.set_session_sync_status(&s1, "secret_blocked").unwrap();

    // 2. Session with no local Gate 1 hits (blocked by server Gate 2).
    let s2 = f.app.ctx.store.create_session_in("Blocked Gate2", "/w", "frag", "frag-team", "rw").unwrap();
    let seg2 = f
        .app
        .ctx
        .store
        .upsert_segment(&SegmentUpsert {
            agent: AgentKind::Claude,
            native_id: "rec_g2",
            transcript_path: "/rec_g2",
            cwd: "/w",
            meta: &SegmentMeta::default(),
        })
        .unwrap();
    f.app
        .ctx
        .store
        .insert_items(
            &seg2,
            &[ParsedItem {
                source_ref: "u1".into(),
                kind: ItemKind::User,
                text: Some("normal text flagged by custom server regex".into()),
                tool: None,
                ts: Some(100),
                starts_turn: true,
            }],
        )
        .unwrap();
    f.app.ctx.store.attach_segment(&seg2, &s2).unwrap();
    f.app.ctx.store.set_session_sync_status(&s2, "secret_blocked").unwrap();

    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");

    // Open recovery modal on s1 -> must show rule + masked preview, never raw PAT.
    f.app.sel = f
        .app
        .list_rows
        .iter()
        .position(|r| matches!(r, ListRow::Local { session, .. } if session.id == s1))
        .unwrap();
    f.app.on_key(ch('p'));
    let screen1 = render(&mut f.app, 100, 24);
    assert!(screen1.contains("github_token"), "missing Gate 1 rule in Recovery modal:\n{screen1}");
    assert!(screen1.contains("ghp_****wxyz"), "missing masked preview in Recovery modal:\n{screen1}");
    assert!(!screen1.contains(raw_pat), "raw secret leaked in Recovery modal:\n{screen1}");
    f.app.on_key(code(KeyCode::Esc));

    // Open recovery modal on s2 -> must show concise Gate 2 fallback message.
    f.app.sel = f
        .app
        .list_rows
        .iter()
        .position(|r| matches!(r, ListRow::Local { session, .. } if session.id == s2))
        .unwrap();
    f.app.on_key(ch('p'));
    let screen2 = render(&mut f.app, 100, 24);
    assert!(screen2.contains("Gate 2"), "missing Gate 2 fallback in Recovery modal:\n{screen2}");
}

#[test]
fn failed_workspace_resume_releases_acquired_rw_lock() {
    use std::io::{BufRead, BufReader, Read, Write as _};
    use std::net::TcpListener;
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let locks = Arc::new(AtomicUsize::new(0));
    let unlocks = Arc::new(AtomicUsize::new(0));
    let locks_bg = Arc::clone(&locks);
    let unlocks_bg = Arc::clone(&unlocks);

    let server = std::thread::spawn(move || {
        // Expect 3 requests: GET session, POST lock, POST unlock.
        for _ in 0..3 {
            let Ok((mut stream, _)) = listener.accept() else { break };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let path = parts.next().unwrap_or("").to_string();
            let mut cl = 0usize;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                    break;
                }
                if let Some((k, v)) = h.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    cl = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body_buf = vec![0u8; cl];
            if cl > 0 {
                let _ = reader.read_exact(&mut body_buf);
            }
            let (status, resp) = if method == "GET" && path == "/v1/workspaces/frag-team/sessions/snap_multi" {
                (
                    200,
                    serde_json::json!({
                        "id": "snap_multi",
                        "workspace_id": "frag-team",
                        "title": "Multi Agent RW",
                        "summary": "Multi Agent RW",
                        "topics": [],
                        "shared_by": "alice",
                        "access_mode": "rw",
                        "locked_by": null,
                        "lock_expires_at": null,
                        "version": 1,
                        "turns": [{"role": "user", "text": "hello"}],
                        "tools_included": false,
                        "created_at": "2026-12-09T10:00:00Z",
                        "updated_at": "2026-12-09T10:00:00Z"
                    })
                    .to_string(),
                )
            } else if method == "POST" && path == "/v1/workspaces/frag-team/sessions/snap_multi/lock" {
                locks_bg.fetch_add(1, Ordering::SeqCst);
                (
                    200,
                    serde_json::json!({
                        "lock_token": "tok_m7",
                        "locked_by": "alice",
                        "lock_expires_at": "2099-12-09T10:30:00Z",
                        "version": 1
                    })
                    .to_string(),
                )
            } else if method == "POST" && path == "/v1/workspaces/frag-team/sessions/snap_multi/unlock" {
                let body_txt = String::from_utf8_lossy(&body_buf);
                assert!(body_txt.contains("tok_m7"), "unlock must send acquired lock_token: {body_txt}");
                unlocks_bg.fetch_add(1, Ordering::SeqCst);
                (200, r#"{"ok":true}"#.to_string())
            } else {
                (404, "{}".to_string())
            };
            let http = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                resp.len()
            );
            let _ = stream.write_all(http.as_bytes());
        }
    });

    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", &format!("http://{addr}"), "rw");
    crate::config::save_workspace_token(&f.app.ctx.paths, "frag-team", "frag_ws_test_m7").unwrap();

    // Multi-agent local rw session (Claude + Codex) linked to snap_multi v1.
    let sid = f
        .app
        .ctx
        .store
        .create_session_in("Multi Agent RW", "/w", "frag", "frag-team", "rw")
        .unwrap();
    let seg_cl = f
        .app
        .ctx
        .store
        .upsert_segment(&SegmentUpsert {
            agent: AgentKind::Claude,
            native_id: "m7_cl",
            transcript_path: "/m7_cl",
            cwd: "/w",
            meta: &SegmentMeta::default(),
        })
        .unwrap();
    f.app
        .ctx
        .store
        .insert_items(
            &seg_cl,
            &[ParsedItem {
                source_ref: "u1".into(),
                kind: ItemKind::User,
                text: Some("hello".into()),
                tool: None,
                ts: Some(100),
                starts_turn: true,
            }],
        )
        .unwrap();
    f.app.ctx.store.refresh_segment_stats(&seg_cl).unwrap();
    f.app.ctx.store.attach_segment(&seg_cl, &sid).unwrap();

    let seg_cx = f
        .app
        .ctx
        .store
        .upsert_segment(&SegmentUpsert {
            agent: AgentKind::Codex,
            native_id: "m7_cx",
            transcript_path: "/m7_cx",
            cwd: "/w",
            meta: &SegmentMeta::default(),
        })
        .unwrap();
    f.app
        .ctx
        .store
        .insert_items(
            &seg_cx,
            &[ParsedItem {
                source_ref: "u2".into(),
                kind: ItemKind::User,
                text: Some("follow up".into()),
                tool: None,
                ts: Some(200),
                starts_turn: true,
            }],
        )
        .unwrap();
    f.app.ctx.store.refresh_segment_stats(&seg_cx).unwrap();
    f.app.ctx.store.attach_segment(&seg_cx, &sid).unwrap();

    let max_id = f.app.ctx.store.session_max_item_id(&sid).unwrap();
    f.app
        .ctx
        .store
        .set_session_workspace_sync(&sid, "rw", Some("snap_multi"), 1, max_id)
        .unwrap();

    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");
    f.app.sel = f
        .app
        .list_rows
        .iter()
        .position(|r| matches!(r, ListRow::Local { session, .. } if session.id == sid))
        .unwrap();

    use_file_store(&mut f);
    // Another window holds the snapshot: nothing is pulled, locked or started.
    let other_window = crate::launch::ActiveSessionLock::try_acquire_workspace(&f.app.ctx.paths, "frag-team", "snap_multi").unwrap();
    f.app.on_key(code(KeyCode::Enter));
    assert!(continuing_crew(&f, &sid).is_none());
    assert_eq!(locks.load(Ordering::SeqCst), 0);
    drop(other_window);

    // Enter takes the snapshot reservation and the server lease to pull, and gives both back
    // before the dialog: choosing roles does not keep the team out of the session.
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(f.app.dialog, Some(Dialog::CrewNew(_))));
    assert_eq!((locks.load(Ordering::SeqCst), unlocks.load(Ordering::SeqCst)), (1, 1));
    assert!(!crate::launch::is_session_active(&f.app.ctx.paths, &sid), "source reservation released");
    confirm_continue(&mut f);
    assert!(f.app.pending.is_none() && f.app.dialog.is_none());
    assert!(continuing_crew(&f, &sid).is_some());
    assert_eq!(locks.load(Ordering::SeqCst), 1);
    assert_eq!(unlocks.load(Ordering::SeqCst), 1, "starting the crew takes no second lease");
    assert!(!crate::workspace::has_active_lock_lease(&f.app.ctx.paths, "frag-team", "snap_multi"));
    assert!(!crate::launch::is_session_active(&f.app.ctx.paths, &sid), "source reservation released");
    drop(crate::launch::ActiveSessionLock::try_acquire_workspace(&f.app.ctx.paths, "frag-team", "snap_multi").expect("reservation released"));
    f.app.shutdown();

    server.join().unwrap();
}

#[test]
fn active_session_blocks_reentry_in_both_personal_and_workspace() {
    let mut f = fx();
    // Configure an unreachable remote workspace so any accidental network call fails loudly.
    f.app.ctx.cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
        name: "frag-team".into(),
        url: "http://127.0.0.1:1".into(),
        topics: vec![],
        projects: vec![],
        auto_sync_mins: 5,
        role: "rw".into(),
        auto_publish: crate::config::AutoPublishMode::Live,
        ca_cert: None,
        allow_insecure_http: true,
    });

    // 1. Personal session open in another window.
    let p_sid = f.claude_sid.clone();
    let _p_guard = crate::launch::ActiveSessionLock::try_acquire(&f.app.ctx.paths, &p_sid).unwrap();
    f.app.reload();
    f.app.sel = f.app.sessions.iter().position(|s| s.id == p_sid).unwrap();

    let personal_out = render(&mut f.app, 120, 20);
    assert!(personal_out.contains("[open]"), "expected [open] badge in Personal list:\n{personal_out}");

    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none(), "must not open already-open Personal session");
    assert!(
        f.app.msg.as_ref().is_some_and(|m| m.text.contains("already open in another frag window")),
        "{:?}",
        f.app.msg.as_ref().map(|m| m.text.as_str())
    );

    // 2. Workspace rw session open in another window (must block BEFORE touching remote server!).
    let w_sid = f.mixed_sid.clone();
    f.app.ctx.store.set_session_workspace(&w_sid, "frag-team", "rw").unwrap();
    let max_id = f.app.ctx.store.session_max_item_id(&w_sid).unwrap();
    f.app.ctx.store.set_session_workspace_sync(&w_sid, "rw", Some("snap_active"), 1, max_id).unwrap();
    let _w_guard = crate::launch::ActiveSessionLock::try_acquire(&f.app.ctx.paths, &w_sid).unwrap();

    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");
    let ws_out = render(&mut f.app, 120, 20);
    assert!(ws_out.contains("[open]"), "expected [open] badge in Workspace list:\n{ws_out}");

    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none(), "must not launch already-open Workspace session");
    assert!(
        f.app.msg.as_ref().is_some_and(|m| m.text.contains("already open in another frag window")),
        "{:?}",
        f.app.msg.as_ref().map(|m| m.text.as_str())
    );

    // Dropping the lock allows normal entry again.
    drop(_p_guard);
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "personal");
    f.app.sel = f.app.sessions.iter().position(|s| s.id == p_sid).unwrap();
    use_file_store(&mut f);
    f.app.on_key(code(KeyCode::Enter));
    confirm_continue(&mut f);
    assert!(continuing_crew(&f, &p_sid).is_some(), "re-entry must succeed once other window closes");
    f.app.shutdown();
}


#[test]
fn stop_key_on_a_plain_session_still_moves_up_and_scrolls() {
    let mut f = fx();
    f.app.sel = f.app.sessions.len().saturating_sub(1).min(1);
    let before = f.app.sel;
    f.app.on_key(ch('k'));
    assert!(f.app.dialog.is_none());
    assert_eq!(f.app.sel, before.saturating_sub(1));
    f.app.on_key(ch('v'));
    assert!(matches!(f.app.screen, Screen::Detail(_)));
    f.app.on_key(ch('k'));
    assert!(f.app.dialog.is_none());
}

#[test]
fn crew_host_applies_inbox_commands_and_releases_the_session() -> anyhow::Result<()> {
    use crate::crew::{config::CrewConfig, db, driver::mock::Script, engine::{Command, Engine, NewCrew}};
    use crate::crew::model::Changes;
    use super::crew_host::CrewHost;
    use std::time::{Duration, Instant};

    let root = tempfile::tempdir()?;
    let paths = crate::config::Paths::with_home(&root.path().join("home"));
    paths.ensure()?;
    let store = crate::store::Store::open(&paths.db)?;
    let script: Script = serde_json::from_value(serde_json::json!({
        "coordinator": [[{"event": "sleep_ms", "data": {"ms": 10000}}]]
    }))?;
    let engine = Engine::create(crate::store::Store::open(&paths.db)?, paths.clone(),
        CrewConfig { changes: Changes::Off, ..CrewConfig::default() }, script, NewCrew {
            title: "Host fixture", goal: "Keep running", folder: root.path(), preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    let sid = engine.id().to_owned();
    let mut host = CrewHost::default();
    host.start(engine, Command::Run)?;
    assert!(host.contains(&sid));
    assert!(crate::launch::is_session_active(&paths, &sid));
    let message = crate::crew::engine::enqueue_user(&store, &sid, Command::Message("Message from TUI".into()), None)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while db::inbox_result(&store.conn, &sid, message)?.0 != "applied" {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let stop = crate::crew::engine::enqueue_user(&store, &sid, Command::Stop, None)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while host.contains(&sid) {
        assert!(Instant::now() < deadline);
        for (_, result) in host.poll().1 { assert_eq!(result?, "stopped"); }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(db::inbox_result(&store.conn, &sid, stop)?.0, "applied");
    assert!(db::events(&store.conn, &sid)?.iter().any(|e| e.text == "Message from TUI"));
    assert!(!crate::launch::is_session_active(&paths, &sid));
    Ok(())
}

#[test]
fn crew_list_keeps_state_at_four_sizes_and_hides_role_sessions() -> anyhow::Result<()> {
    let mut fx = fx();
    let db = &fx.app.ctx.store.conn;
    for (id, title) in [("question", "Needs an answer"), ("running", "Crew working"), ("stopped", "Stopped crew")] {
        db.execute("INSERT INTO sessions(id,title,cwd,created_at,updated_at,kind) VALUES(?1,?2,'/work',10,10,'crew')", [id, title])?;
        let runtime = if id == "question" { r#"{"waiting":{"Question":{"id":1}}}"# }
            else { r#"{"active":{"role":"tester"}}"# };
        db.execute("INSERT INTO crews VALUES(?1,?2,'default','{}','ask','off','{}',NULL,NULL,'{}',?3,10,10)",
            [id, match id { "question" => "waiting", "stopped" => "stopped", _ => "running" }, runtime])?;
        crate::crew::db::init_roles(db, id, std::path::Path::new("/work"), &crate::crew::config::CrewConfig::default().preset("default")?)?;
    }
    for (ord, status) in [(1, "accepted"), (2, "skipped"), (3, "pending"), (4, "pending")] {
        db.execute("INSERT INTO crew_tasks(session_id,ord,title,details_md,verify_md,status,tries)
            VALUES('stopped',?1,'Task','','',?2,0)", rusqlite::params![ord, status])?;
    }
    fx.app.sort = Sort { col: SortCol::State, desc: false };
    fx.app.reload();
    assert_eq!(fx.app.sessions[0].id, "question");
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("State") && out.contains("! 0/0 question")
            && out.contains("◐ 0/0 Tester") && out.contains("native"), "{out}");
    }
    let list = render_buffer(&mut fx.app, 120, 30);
    assert!(styled_text(&list, "! 1 in bg needs you", super::theme::warn()));
    assert!(styled_text(&list, "■ 2/4 stopped", super::theme::dim()));
    fx.app.sel = 0;
    fx.app.on_key(ch('v'));
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("Roles") && out.contains("Coordinator") && out.contains("Executor"), "{out}");
    fx.app.on_key(code(KeyCode::Esc));
    fx.app.view = View::Hidden;
    fx.app.reload();
    assert!(fx.app.sessions.iter().all(|s| s.hidden.as_deref() != Some("crew-role")));
    Ok(())
}

#[test]
fn crew_new_folder_size_check_is_debounced_and_ignores_stale_results() -> anyhow::Result<()> {
    let mut fx = fx();
    let folder = fx.dir.path().join("big");
    std::fs::create_dir_all(folder.join("sub"))?;
    for name in ["a", "b", "c", "sub/a", "sub/b", "sub/c"] { std::fs::write(folder.join(name), "x")?; }
    fx.app.cwd = folder.display().to_string();
    fx.app.ctx.cfg.crew.changes = crate::crew::model::Changes::Snapshots;
    fx.app.ctx.cfg.crew.snapshot_max_files = 2;
    fx.app.on_key(ch('n'));
    let state = |fx: &Fx| match &fx.app.dialog { Some(Dialog::CrewNew(form)) => form.size_state(), _ => panic!("expected the dialog") };
    wait_until("first size check", || { fx.app.tick(); state(&fx).1.is_some() });
    assert_eq!(state(&fx), (1, Some(2)));
    // Typing in the folder field starts no check per keystroke, and the old result is stale.
    fx.app.on_key(code(KeyCode::Down));
    for c in "/sub".chars() { fx.app.on_key(ch(c)); fx.app.tick(); }
    assert_eq!(state(&fx), (1, None), "no check while typing");
    std::thread::sleep(std::time::Duration::from_millis(350));
    wait_until("debounced size check", || { fx.app.tick(); state(&fx).1.is_some() });
    assert_eq!(state(&fx).0, 2, "one check after the folder stayed unchanged");
    Ok(())
}

#[test]
fn crew_new_dialog_says_when_a_big_folder_tracks_edited_files_only() -> anyhow::Result<()> {
    let mut fx = fx();
    let folder = fx.dir.path().join("big");
    std::fs::create_dir_all(folder.join("node_modules"))?;
    for name in ["a", "b", "c", "node_modules/x", "node_modules/y"] { std::fs::write(folder.join(name), "x")?; }
    fx.app.cwd = folder.display().to_string();
    fx.app.ctx.cfg.crew.changes = crate::crew::model::Changes::Snapshots;
    fx.app.ctx.cfg.crew.snapshot_max_files = 2;
    fx.app.on_key(ch('n'));
    let start = std::time::Instant::now();
    let mut out = String::new();
    while start.elapsed() < std::time::Duration::from_secs(10) {
        out = render(&mut fx.app, 120, 30);
        if out.contains("big folder") { break; }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(out.contains("big folder (>2 files): tracks edited files only"), "{out}");
    for (w, h) in [(60, 16), (50, 30), (160, 8)] {
        let flat = render(&mut fx.app, w, h).replace('│', " ").split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("big folder (>2 files): tracks edited files only"), "{w}x{h}: {flat}");
    }
    assert!(crate::crew::changes::too_many_files(&folder, 2, 1 << 20)?);
    // node_modules does not count.
    assert!(!crate::crew::changes::too_many_files(&folder, 3, 1 << 20)?);
    Ok(())
}

#[test]
fn crew_new_dialog_creates_an_idle_mock_crew_and_backs_up_presets() -> anyhow::Result<()> {
    let mut fx = fx();
    fx.app.cwd = fx.dir.path().display().to_string();
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    fx.app.ctx.cfg.crew.changes = crate::crew::model::Changes::Off;
    let path = fx.app.ctx.paths.config_dir.join("config.toml");
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, "# keep this comment\n")?;
    fx.app.on_key(ch('n'));
    let Some(Dialog::CrewNew(form)) = &mut fx.app.dialog else { panic!("expected crew dialog") };
    form.mock_script = Some(crate::crew::driver::mock::Script::default());
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("New session") && out.contains("Title") && out.contains("enter"), "{out}");
    }
    type_str(&mut fx.app, "Fixture crew");
    fx.app.on_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    type_str(&mut fx.app, "fixture");
    fx.app.on_key(code(KeyCode::Enter));
    let config = std::fs::read_to_string(&path)?;
    assert!(config.contains("# keep this comment") && config.contains("fixture"));
    assert!(std::fs::read_dir(path.parent().unwrap())?.filter_map(Result::ok)
        .any(|entry| entry.file_name().to_string_lossy().starts_with("config.toml.bak.")));
    fx.app.on_key(code(KeyCode::Enter));
    settle_crew_start(&mut fx.app);
    let Screen::Console(console) = &fx.app.screen else { panic!("expected crew console") };
    let store = Store::open(&fx.app.ctx.paths.db)?;
    assert_eq!(store.session(&console.sid)?.title, "Fixture crew");
    assert_eq!(crate::crew::db::crew(&store.conn, &console.sid)?.status, "idle");
    fx.app.shutdown();
    Ok(())
}

#[test]
fn crew_start_is_pending_once_and_is_hosted_after_the_dialog_closes() -> anyhow::Result<()> {
    use crate::crew::{driver::mock::Script, model::{Changes, Routing}};
    let mut fx = fx();
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    let folder = fx.dir.path().join("repo");
    std::fs::create_dir(&folder)?;
    let git = |args: &[&str]| -> anyhow::Result<()> {
        let output = std::process::Command::new("git").current_dir(&folder).args(args).output()?;
        anyhow::ensure!(output.status.success(), "git: {}", String::from_utf8_lossy(&output.stderr));
        Ok(())
    };
    git(&["init", "-q", "-b", "base"])?;
    git(&["config", "user.name", "F"])?;
    git(&["config", "user.email", "f@example.invalid"])?;
    git(&["-c", "user.name=F", "-c", "user.email=f@example.invalid", "commit", "-q", "--allow-empty", "-m", "Base"])?;
    fx.app.ctx.cfg.crew.changes = Changes::Git;
    fx.app.cwd = folder.display().to_string();
    fx.app.on_key(ch('n'));
    settle_folder(&mut fx.app);
    crew_dialog(&mut fx.app).mock_script = Some(Script::default());
    crew_dialog(&mut fx.app).routing = Routing::Fixed;
    type_str(&mut fx.app, "Background crew");
    fx.app.on_key(code(KeyCode::Enter));
    assert!(matches!(fx.app.screen, Screen::List));
    for (width, height) in [(160, 40), (120, 30), (60, 16), (50, 30), (160, 8)] {
        let out = render(&mut fx.app, width, height);
        assert!(out.contains("starting…") && out.contains("esc Close"), "{width}x{height}\n{out}");
    }
    fx.app.on_key(code(KeyCode::Enter));
    fx.app.on_key(code(KeyCode::Esc));
    assert!(fx.app.dialog.is_none());
    let mut sid = None;
    wait_until("crew started after dialog close", || {
        fx.app.tick();
        sid = fx.app.sessions.iter().find(|session| session.title == "Background crew").map(|session| session.id.clone());
        sid.is_some() && fx.app.msg.as_ref().is_some_and(|message| message.text.ends_with(" started"))
    });
    assert!(matches!(fx.app.screen, Screen::List));
    assert_eq!(fx.app.ctx.store.conn.query_row("SELECT COUNT(*) FROM crews", [], |row| row.get::<_, i64>(0))?, 1);
    let sid = sid.unwrap();
    let crew = crate::crew::db::crew(&fx.app.ctx.store.conn, &sid)?;
    let runtime: serde_json::Value = serde_json::from_str(&crew.runtime)?;
    assert_eq!(runtime["routing"], "fixed");
    let branch = std::process::Command::new("git").current_dir(&folder).args(["branch", "--show-current"]).output()?;
    assert_eq!(String::from_utf8(branch.stdout)?.trim(), format!("frag/{sid}"));
    fx.app.shutdown();
    Ok(())
}

#[test]
fn quit_cancels_a_hung_crew_start_and_ctrl_c_rolls_back_an_unclaimed_start() -> anyhow::Result<()> {
    use crate::crew::{driver::mock::Script, model::Changes};
    use std::fs;
    use std::time::{Duration, Instant};
    for hung in [true, false] {
        let mut fx = fx();
        // The application opens the on-disk database before launching a startup worker.
        fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
        let folder = fx.dir.path().join("repo");
        fs::create_dir(&folder)?;
        let git = |args: &[&str]| -> anyhow::Result<String> {
            let output = std::process::Command::new("git").current_dir(&folder).args(args).output()?;
            anyhow::ensure!(output.status.success(), "git: {}", String::from_utf8_lossy(&output.stderr));
            Ok(String::from_utf8(output.stdout)?.trim().to_owned())
        };
        git(&["init", "-q", "-b", "base"])?;
        git(&["config", "user.name", "F"])?;
        git(&["config", "user.email", "f@example.invalid"])?;
        fs::write(folder.join(".gitattributes"), "source filter=slow\n")?;
        fs::write(folder.join("source"), "base\n")?;
        git(&["add", "."])?;
        git(&["-c", "user.name=F", "-c", "user.email=f@example.invalid", "commit", "-qm", "Base"])?;
        fx.app.ctx.cfg.crew.changes = Changes::Git;
        fx.app.cwd = folder.display().to_string();
        fx.app.on_key(ch('n'));
        settle_folder(&mut fx.app);
        crew_dialog(&mut fx.app).mock_script = Some(Script::default());
        type_str(&mut fx.app, "Cancelled crew");
        let helper = fx.dir.path().join("helper");
        if hung {
            git(&["read-tree", "--empty"])?;
            git(&["read-tree", "HEAD"])?;
            git(&["config", "filter.slow.clean", "sleep 30 & echo $! > ../helper; wait"])?;
        }
        fx.app.on_key(code(KeyCode::Enter));
        let form = crew_dialog(&mut fx.app);
        assert!(form.starting, "start was not queued: {:?}", form.error);
        if hung {
            wait_until("startup filter wrote its PID", || fs::read_to_string(&helper)
                .is_ok_and(|pid| pid.strip_suffix('\n').is_some_and(|pid| pid.parse::<u32>().is_ok())));
        } else {
            wait_until("startup published without hosting", || fx.app.ctx.store.conn.query_row(
                "SELECT COUNT(*) FROM crews", [], |row| row.get::<_, i64>(0)).ok() == Some(1));
            assert!(git(&["branch", "--show-current"])?.starts_with("frag/"));
        }
        let time = Instant::now();
        fx.app.on_key(if hung { ch('q') } else { KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL) });
        assert!(fx.app.quit);
        fx.app.shutdown();
        assert!(time.elapsed() < Duration::from_secs(3));
        if hung { crate::query_child::tests::assert_process_stopped(fs::read_to_string(helper)?.trim()); }
        assert!(!folder.join(".git/index.lock").exists());
        assert_eq!(git(&["branch", "--show-current"])?, "base");
        assert!(git(&["branch", "--list", "frag/*"])?.is_empty());
        assert_eq!(Store::open(&fx.app.ctx.paths.db)?.conn.query_row(
            "SELECT COUNT(*) FROM crews", [], |row| row.get::<_, i64>(0))?, 0);
    }
    Ok(())
}

#[test]
fn crew_console_keeps_input_and_shows_external_ownership_at_four_sizes() -> anyhow::Result<()> {
    use crate::crew::{config::CrewConfig, driver::mock::Script, engine::{Engine, NewCrew}, model::Changes};
    let mut fx = fx();
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    let paths = fx.app.ctx.paths.clone();
    let engine = Engine::create(Store::open(&paths.db)?, paths.clone(),
        CrewConfig { changes: Changes::Off, ..CrewConfig::default() }, Script::default(), NewCrew {
            title: "Console fixture", goal: "Keep it visible", folder: fx.dir.path(), preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    let sid = engine.id().to_owned();
    let lock = crate::launch::ActiveSessionLock::try_acquire(&paths, &sid)?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    assert!(matches!(fx.app.screen, Screen::Console(_)));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        for text in ["Console fixture", "Roles", "Tasks", "Chat", "Read-only", "Message"] {
            assert!(out.contains(text), "{text}:\n{out}");
        }
    }
    fx.app.on_key(code(KeyCode::Esc));
    assert!(matches!(fx.app.screen, Screen::List));
    assert!(crate::launch::is_session_active(&paths, &sid));
    drop(lock);
    Ok(())
}

#[test]
fn crew_chat_composes_tool_results_and_attributes_answers() -> anyhow::Result<()> {
    use crate::crew::{config::CrewConfig, db::{self, EventInput}, driver::mock::Script,
        engine::{Engine, NewCrew}, model::{Changes, Role}};
    use serde_json::{Value, json};
    let mut fx = fx();
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    let paths = fx.app.ctx.paths.clone();
    let engine = Engine::create(Store::open(&paths.db)?, paths,
        CrewConfig { changes: Changes::Off, ..CrewConfig::default() }, Script::default(), NewCrew {
            title: "Chat fixture", goal: "Keep it visible", folder: fx.dir.path(), preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    let sid = engine.id().to_owned();
    let add = |kind, role, parent, text, payload| db::event(&fx.app.ctx.store.conn, &sid,
        EventInput { kind, role, task: None, parent, text, payload });
    let parent = add("tool_start", Some(Role::Executor), None, "Inspect code", json!({"name":"Read"}))?;
    let child = add("subagent_start", Some(Role::Executor), Some(parent), "", json!({"name":"Explore"}))?;
    add("tool_result", Some(Role::Executor), Some(child), "result payload", Value::Null)?;
    add("question", Some(Role::Executor), None, "Which option?", json!({"question_id":2}))?;
    add("answer", None, None, "The first", json!({"question_id":2,"answered_by":"you"}))?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let ctrl_o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
    type_str(&mut fx.app, "Draft");
    let folded = render(&mut fx.app, 120, 30);
    assert!(folded.contains("▸ 2 steps · 1 read, 1 tool") && !folded.contains("result payload"), "{folded}");
    fx.app.on_key(ctrl_o);
    let all = render(&mut fx.app, 120, 30);
    assert!(all.contains("▾ 2 steps") && all.contains("result payload"), "{all}");
    let Screen::Console(console) = &fx.app.screen else { panic!("expected console") };
    assert_eq!(console.draft(), "Draft");
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(ctrl_o);
    let closed = render(&mut fx.app, 120, 30);
    assert!(closed.contains("▸ 2 steps") && !closed.contains("result payload"), "{closed}");
    fx.app.on_key(code(KeyCode::Up));
    fx.app.on_key(code(KeyCode::Enter));
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("Read") && out.contains("Explore") && out.contains("? asks: Which option?")
        && out.contains("  ❯ The first") && !out.contains("result payload"), "{out}");
    fx.app.on_key(code(KeyCode::End));
    fx.app.on_key(code(KeyCode::Up)); // Stop on Explore, past the answer and question.
    fx.app.on_key(code(KeyCode::Enter));
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("result payload"), "{out}");
    Ok(())
}

#[test]
fn crew_chat_shows_whole_messages_and_scrolls_through_them() -> anyhow::Result<()> {
    use crate::crew::{db::{self, EventInput}, model::Role};
    use serde_json::{Value, json};
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Reading fixture")?;
    let add = |kind, role, text: &str, payload| db::event(&fx.app.ctx.store.conn, &sid,
        EventInput { kind, role, task: None, parent: None, text, payload });
    let long = (1..=60).map(|n| format!("- point{n:02} with some words to wrap")).collect::<Vec<_>>().join("\n");
    add("user", None, &format!("pasted\n{long}\nlastpasted"), Value::Null)?;
    add("tool_start", Some(Role::Executor), &format!("first line of a command {} toolend", "x".repeat(200)), json!({"name":"Bash"}))?;
    add("message", Some(Role::Coordinator), &format!("Report\n{long}\nlastpoint"), Value::Null)?;
    add("message", Some(Role::Coordinator), "Short answer with a second sentence that is longer than one row of a narrow console and ends in finalword", Value::Null)?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    // The newest message is whole at every size, without any key.
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("finalword"), "{w}x{h}\n{out}");
    }
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("lastpoint") && out.contains("• point60"), "{out}");
    // Every line of the long message can be reached, up and down, also with page keys from the input.
    fx.app.on_key(code(KeyCode::Tab));
    for (key, steps) in [(KeyCode::Up, 90), (KeyCode::Down, 90), (KeyCode::PageUp, 8), (KeyCode::PageDown, 8)] {
        let mut seen = render(&mut fx.app, 120, 30);
        for _ in 0..steps {
            fx.app.on_key(code(key));
            seen.push_str(&render(&mut fx.app, 120, 30));
        }
        for n in 1..=60 { assert!(seen.contains(&format!("• point{n:02}")), "{key:?} skips {n}"); }
        assert!(seen.contains("Report") && seen.contains("lastpoint"), "{key:?}");
        if key == KeyCode::Down { fx.app.on_key(code(KeyCode::Tab)); }
    }
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("finalword"), "{out}");
    // A tool call stays one line and a long paste scrolls through its last line.
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(code(KeyCode::Home));
    let mut out = render(&mut fx.app, 120, 30);
    assert!(out.contains("pasted") && !out.contains("lastpasted"), "{out}");
    for _ in 0..5 {
        fx.app.on_key(code(KeyCode::PageDown));
        out.push_str(&render(&mut fx.app, 120, 30));
    }
    assert!(out.contains("lastpasted") && out.contains("first line of a command") && !out.contains("toolend"), "{out}");
    Ok(())
}

#[test]
fn crew_row_counts_the_turns_and_size_of_its_chat() -> anyhow::Result<()> {
    use crate::crew::{db::{self, EventInput}, model::Role};
    use serde_json::{Value, json};
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Counted fixture")?;
    let before = fx.app.ctx.store.session(&sid)?; // the goal is the first turn
    let add = |kind, role, text: &str, payload| db::event(&fx.app.ctx.store.conn, &sid,
        EventInput { kind, role, task: None, parent: None, text, payload });
    add("user", None, &"u".repeat(3_000), Value::Null)?;
    add("turn", Some(Role::Coordinator), &"t".repeat(90_000), Value::Null)?;
    add("message", Some(Role::Coordinator), &"m".repeat(9_000), Value::Null)?;
    add("tool_start", Some(Role::Executor), &"c".repeat(600), json!({"name":"Bash"}))?;
    // What a role was sent stays out of the size; its tool output counts as tool I/O.
    let role: String = fx.app.ctx.store.conn.query_row("SELECT role_session_id FROM crew_roles WHERE session_id=?1 AND role='executor'", [&sid], |r| r.get(0))?;
    fx.app.ctx.store.conn.execute("INSERT INTO segments(id,session_id,position,agent,native_id,transcript_path,cwd,source,turns,dialog_chars,io_chars)
        VALUES('crew:role-1',?1,0,'codex','role-1','crew:role-1','/w','crew',5,50000,700)", [&role])?;
    let row = fx.app.ctx.store.session(&sid)?;
    assert_eq!((row.turns, row.dialog_chars - before.dialog_chars, row.marker_chars, row.io_chars), (2, 12_000, 600, 700));
    assert_eq!(before.turns, 1);
    fx.app.reload();
    let out = render(&mut fx.app, 160, 30);
    let line = out.lines().find(|line| line.contains("Counted fixture")).unwrap();
    assert!(line.contains(" 2 ") && line.contains(" 4k "), "{line}");
    Ok(())
}

#[test]
fn crew_clock_stops_when_the_crew_is_done() -> anyhow::Result<()> {
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Clock fixture")?;
    let db = &fx.app.ctx.store.conn;
    let start = crate::model::now_ms() - 86_400_000;
    db.execute("UPDATE crews SET status='done',runtime_json=json_set(runtime_json,'$.status','done','$.started_at',?2,'$.window_at',?2) WHERE session_id=?1",
        rusqlite::params![sid, start])?;
    crate::crew::db::event(db, &sid, crate::crew::db::EventInput { kind: "message", role: None, task: None, parent: None,
        text: "Finished", payload: serde_json::Value::Null })?;
    db.execute("UPDATE crew_events SET ts=?2 WHERE session_id=?1", rusqlite::params![sid, start + 65_000])?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("✓ Done    1 min ·"), "{out}");
    let Screen::Console(console) = &fx.app.screen else { panic!("expected console") };
    assert_eq!(console.elapsed_seconds(), 65);
    Ok(())
}

#[test]
fn crew_clock_stands_still_while_the_crew_waits_for_an_answer() -> anyhow::Result<()> {
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Waiting clock fixture")?;
    let db = &fx.app.ctx.store.conn;
    let start = crate::model::now_ms() - 86_400_000;
    db.execute("UPDATE crews SET status='waiting',runtime_json=json_set(runtime_json,'$.status','waiting','$.started_at',?2,'$.window_at',?2) WHERE session_id=?1",
        rusqlite::params![sid, start])?;
    crate::crew::db::event(db, &sid, crate::crew::db::EventInput { kind: "ask_user", role: None, task: None, parent: None,
        text: "Which one?", payload: serde_json::Value::Null })?;
    db.execute("UPDATE crew_events SET ts=?2 WHERE session_id=?1", rusqlite::params![sid, start + 125_000])?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("! Needs you    2 min ·"), "{out}");
    let Screen::Console(console) = &fx.app.screen else { panic!("expected console") };
    assert_eq!(console.elapsed_seconds(), 125);
    Ok(())
}

#[test]
fn crew_plan_appears_and_sends_feedback_to_the_coordinator() -> anyhow::Result<()> {
    use crate::crew::{config::CrewConfig, db, driver::mock::Script,
        engine::{Engine, NewCrew}, model::{Changes, Role, TaskInput}};
    use serde_json::json;
    let mut fx = fx();
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    let paths = fx.app.ctx.paths.clone();
    let script = Script::default();
    let engine = Engine::create(Store::open(&paths.db)?, paths,
        CrewConfig { changes: Changes::Off, ..CrewConfig::default() }, script.clone(), NewCrew {
            title: "Plan fixture", goal: "Keep it visible", folder: fx.dir.path(), preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    let sid = engine.id().to_owned();
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let buffer = render_buffer(&mut fx.app, 120, 30);
    assert!(styled_text(&buffer, " 2 Plan ", super::theme::dim()), "{}", buffer_text(&buffer));
    let db = &fx.app.ctx.store.conn;
    db::add_tasks(db, &sid, &[TaskInput { title: "Update sample".into(),
        details_md: "Set the fixture value".into(), verify_md: "Inspect sample".into() }])?;
    db::event(db, &sid, db::EventInput { kind: "plan", role: Some(Role::Planner), task: None,
        parent: None, text: "Planner submitted a plan", payload: json!(1) })?;
    fx.app.crew_mock = Some(script);
    fx.app.tick();
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("2 Plan") && out.contains("Set the fixture value") && out.contains("Inspect sample"), "{out}");
    type_str(&mut fx.app, "@planner add a second check");
    fx.app.on_key(code(KeyCode::Enter));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !db::events(&fx.app.ctx.store.conn, &sid)?.iter().any(|e| e.kind == "user" && e.text.contains("Plan change: @planner")) {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    fx.app.shutdown();
    Ok(())
}

fn settle_diff(app: &mut App) {
    wait_until("captured diff", || match &mut app.screen {
        Screen::Console(console) => !console.poll_diff(&app.ctx.paths.data_dir),
        _ => panic!("expected crew console"),
    });
}

fn settle_folder(app: &mut App) {
    wait_until("folder probes", || {
        let Some(Dialog::CrewNew(form)) = &mut app.dialog else { panic!("expected crew dialog") };
        form.poll_size(&app.ctx);
        !form.size_busy()
    });
}

#[test]
fn crew_diff_shows_the_patch_and_requires_confirmation_for_file_undo() -> anyhow::Result<()> {
    use crate::crew::{changes::Tracker, config::CrewConfig, db, driver::mock::Script,
        engine::{Engine, NewCrew}, model::Changes};
    let mut fx = fx();
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    let paths = fx.app.ctx.paths.clone();
    let folder = fx.dir.path().join("work");
    std::fs::create_dir(&folder)?;
    let file = folder.join("sample.txt");
    std::fs::write(&file, "before fixture\n")?;
    let script = Script::default();
    let engine = Engine::create(Store::open(&paths.db)?, paths, CrewConfig::default(), script.clone(), NewCrew {
        title: "Diff fixture", goal: "Keep it visible", folder: &folder, preset: "default",
        extra: &[], bypass_confirmation: None,
    })?;
    let sid = engine.id().to_owned();
    let db = &fx.app.ctx.store.conn;
    let mut tracker: Tracker = serde_json::from_str(&db::crew(db, &sid)?.tracker)?;
    assert_eq!(tracker.mode, Changes::Snapshots);
    tracker.begin_task(1, "Edit sample")?;
    std::fs::write(&file, "after fixture\n")?;
    tracker.end_task(1, true)?;
    db.execute("UPDATE crews SET status='done',tracked_json=?2,
        runtime_json=json_set(runtime_json,'$.status','done','$.queue',json('[]')) WHERE session_id=?1",
        rusqlite::params![sid, db::encode(&tracker)?])?;
    fx.app.crew_mock = Some(script);
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(ch('3'));
    settle_diff(&mut fx.app);
    fx.app.on_key(code(KeyCode::Down));
    settle_diff(&mut fx.app);
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("sample.txt") && out.contains("-before fixture") && out.contains("+after fixture"), "{out}");
    fx.app.on_key(ch('u'));
    let buffer = render_buffer(&mut fx.app, 120, 30);
    assert!(buffer_text(&buffer).contains("type undo"));
    assert!(styled_text(&buffer, "Confirm changes", super::theme::err()));
    assert_eq!(std::fs::read_to_string(&file)?, "after fixture\n");
    type_str(&mut fx.app, "undo");
    fx.app.on_key(code(KeyCode::Enter));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    // Undo displaces the file before it links the restored one: a read may briefly find nothing.
    while std::fs::read_to_string(&file).ok().as_deref() != Some("before fixture\n") {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    fx.app.shutdown();
    Ok(())
}

#[test]
fn crew_roles_edits_save_through_the_engine_and_keep_required_roles() -> anyhow::Result<()> {
    use crate::crew::{config::CrewConfig, db, driver::mock::Script,
        engine::{Engine, NewCrew}, model::{Changes, Role}};
    let mut fx = fx();
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    let fake = crew_catalog_fixture(&mut fx);
    offer_fixture_role_options(&fake);
    let paths = fx.app.ctx.paths.clone();
    let script = Script::default();
    let cfg = CrewConfig { changes: Changes::Off, ..CrewConfig::default() };
    let roles = cfg.preset("default")?;
    let engine = Engine::create_with_roles(Store::open(&paths.db)?, paths, cfg, script.clone(), NewCrew {
        title: "Roles fixture", goal: "", folder: fx.dir.path(), preset: "default",
        extra: &[], bypass_confirmation: None,
    }, roles)?;
    let sid = engine.id().to_owned();
    fx.app.crew_mock = Some(script);
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(ch('4'));
    fx.app.on_key(code(KeyCode::Down));
    fx.app.on_key(code(KeyCode::Down));
    fx.app.on_key(ch('o'));
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("executor is required") && out.contains("Last task"), "{out}");
    fx.app.on_key(code(KeyCode::Tab));
    settle_catalogs(&mut fx.app);
    type_str(&mut fx.app, "/model fixture-model");
    fx.app.on_key(code(KeyCode::Enter));
    assert!(render(&mut fx.app, 120, 30).contains("Model for Executor"));
    assert_ne!(db::crew(&fx.app.ctx.store.conn, &sid)?.roles[&Role::Executor].as_ref().unwrap().model, "fixture-model");
    fx.app.on_key(code(KeyCode::Enter));
    fx.app.on_key(code(KeyCode::Enter));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while db::crew(&fx.app.ctx.store.conn, &sid)?.roles[&Role::Executor].as_ref().unwrap().model != "fixture-model" {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    fx.app.shutdown();
    Ok(())
}

#[test]
fn crew_input_completes_roles_and_recalls_multiline_history() {
    use super::crew_input::Input;
    let mut input = Input::default();
    for c in "@rev".chars() { input.key(ch(c)); }
    assert!(input.complete());
    assert_eq!(input.text(), "@reviewer ");
    input.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    input.key(ch('x'));
    assert_eq!(input.text(), "@reviewer \nx");
    input.remember();
    assert!(input.text().is_empty());
    input.key(code(KeyCode::Up));
    assert_eq!(input.text(), "@reviewer \nx");
    input.key(code(KeyCode::Down));
    assert!(input.text().is_empty());
}

fn crew_fixture(fx: &mut Fx, title: &str) -> anyhow::Result<(String, crate::crew::driver::mock::Script)> {
    use crate::crew::{config::CrewConfig, driver::mock::Script, engine::{Engine, NewCrew}, model::Changes};
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    let paths = fx.app.ctx.paths.clone();
    let script = Script::default();
    let engine = Engine::create(Store::open(&paths.db)?, paths,
        CrewConfig { changes: Changes::Off, ..CrewConfig::default() }, script.clone(), NewCrew {
            title, goal: "Keep it visible", folder: fx.dir.path(), preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    fx.app.crew_mock = Some(script.clone());
    Ok((engine.id().to_owned(), script))
}

/// Puts a crew in the waiting state the engine would leave, with its inbox row.
fn crew_wait(fx: &Fx, sid: &str, waiting: serde_json::Value, event: (&str, &str, serde_json::Value)) -> anyhow::Result<i64> {
    use crate::crew::{db, model::Role};
    let db = &fx.app.ctx.store.conn;
    let id = db::enqueue(db, sid, Role::Coordinator, "t1", "crew_ask_user", &serde_json::json!({}))?;
    db::resolve(db, sid, id, "waiting", &serde_json::Value::Null, "engine")?;
    let mut waiting = waiting;
    let kind = waiting.as_object().unwrap().keys().next().unwrap().clone();
    waiting[&kind]["id"] = id.into();
    db.execute("UPDATE crews SET status='waiting',runtime_json=json_set(runtime_json,'$.status','waiting','$.waiting',json(?2)) WHERE session_id=?1",
        rusqlite::params![sid, waiting.to_string()])?;
    db::event(db, sid, db::EventInput { kind: event.0, role: None, task: None, parent: None, text: event.1, payload: event.2 })?;
    Ok(id)
}

fn wait_for(mut done: impl FnMut() -> anyhow::Result<bool>) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !done()? {
        assert!(std::time::Instant::now() < deadline, "timed out");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(())
}

#[test]
fn crew_console_question_mark_types_in_input_and_opens_help_in_panel() -> anyhow::Result<()> {
    let mut fx = fx();
    crew_fixture(&mut fx, "Question marks")?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    type_str(&mut fx.app, "? Ready?");
    assert!(fx.app.dialog.is_none());
    let Screen::Console(console) = &fx.app.screen else { panic!("expected console") };
    assert_eq!(console.draft(), "? Ready?");
    let input = render(&mut fx.app, 120, 30);
    assert!(input.contains("/pause Pause") && input.contains("F1 Keys"), "{input}");
    fx.app.on_key(code(KeyCode::F(1)));
    assert!(matches!(fx.app.dialog, Some(Dialog::Help)));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let help = render(&mut fx.app, w, h);
        for label in ["Crew keys", "Shift + drag", "Ctrl+O", "F1 / ? (in panel)", "p / /pause", "/resume [text]"] {
            assert!(help.contains(label), "{label} at {w}x{h}\n{help}");
        }
        if w >= 60 { assert!(help.contains("Expand or fold all Chat steps"), "{help}"); }
    }
    fx.app.on_key(code(KeyCode::Esc));
    fx.app.on_key(code(KeyCode::Tab));
    let panel = render(&mut fx.app, 120, 30);
    assert!(panel.contains("p Pause") && panel.contains("? Keys"), "{panel}");
    fx.app.on_key(ch('?'));
    assert!(matches!(fx.app.dialog, Some(Dialog::Help)));
    fx.app.on_key(code(KeyCode::Esc));
    fx.app.on_key(code(KeyCode::F(1)));
    assert!(matches!(fx.app.dialog, Some(Dialog::Help)));
    Ok(())
}

#[test]
fn crew_resume_question_goes_directly_or_through_the_message_editor() -> anyhow::Result<()> {
    use super::console::Action;
    use crate::crew::engine::Command;
    let mut fx = fx();
    crew_fixture(&mut fx, "Resume")?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    for menu in [false, true] {
        type_str(&mut fx.app, "/resume");
        if menu {
            fx.app.on_key(code(KeyCode::Enter));
            let out = render(&mut fx.app, 120, 30);
            assert!(out.contains("Resume crew") && out.contains("Resume with message"), "{out}");
            fx.app.on_key(code(KeyCode::Down));
            fx.app.on_key(code(KeyCode::Enter));
        } else {
            fx.app.on_key(ch(' '));
        }
        type_str(&mut fx.app, "some question?");
        assert!(fx.app.dialog.is_none());
        let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
        assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
            Some(Action::Command(Command::ResumeWith(text))) if text == "some question?"));
        console.submitted(0);
    }
    Ok(())
}

#[test]
fn crew_input_slash_commands_become_engine_commands_and_unknown_ones_fail() -> anyhow::Result<()> {
    use super::console::Action;
    use crate::crew::{engine::Command, model::{Approvals, Role}};
    let mut fx = fx();
    crew_fixture(&mut fx, "Input fixture")?;
    let fake = crew_catalog_fixture(&mut fx);
    offer_fixture_role_options(&fake);
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    settle_catalogs(&mut fx.app);
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    let mut send = |text: &str| -> anyhow::Result<Option<Action>> {
        console.key(&fx.app.ctx, KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))?;
        for c in text.chars() { console.key(&fx.app.ctx, ch(c))?; }
        let mut action = console.key(&fx.app.ctx, code(KeyCode::Enter))?;
        if matches!(text, "/pause" | "/resume" | "/stop" | "/routing") {
            assert!(action.is_none());
            action = console.key(&fx.app.ctx, code(KeyCode::Enter))?;
        }
        if text == "/steer" {
            assert!(action.is_none());
            assert!(console.key(&fx.app.ctx, code(KeyCode::Enter))?.is_none());
            for c in "use tabs".chars() { console.key(&fx.app.ctx, ch(c))?; }
            action = console.key(&fx.app.ctx, code(KeyCode::Enter))?;
        }
        if text.starts_with("/model") || text.starts_with("/effort") {
            assert!(action.is_none());
            action = console.key(&fx.app.ctx, code(KeyCode::Enter))?;
            if text.starts_with("/model") {
                assert!(action.is_none());
                action = console.key(&fx.app.ctx, code(KeyCode::Enter))?;
            }
        }
        if action.is_some() { console.submitted(0); }
        Ok(action)
    };
    assert!(matches!(send("/pause")?, Some(Action::Command(Command::Pause))));
    assert!(matches!(send("/resume")?, Some(Action::Command(Command::Resume))));
    assert!(matches!(send("/stop")?, Some(Action::Command(Command::Stop))));
    assert!(matches!(send("/steer")?, Some(Action::Command(Command::Steer(text))) if text == "use tabs"));
    assert!(matches!(send("/steer use tabs")?, Some(Action::Command(Command::Steer(text))) if text == "use tabs"));
    assert!(matches!(send("/fix the typo")?, Some(Action::Command(Command::Message(text))) if text == "Fix request: the typo"));
    assert!(matches!(send("hello crew")?, Some(Action::Command(Command::Message(text))) if text == "hello crew"));
    assert!(matches!(send("  Čo teraz?  ")?, Some(Action::Command(Command::Message(text))) if text == "  Čo teraz?  "));
    assert!(matches!(send("/approvals ask")?, Some(Action::Command(Command::Approvals(Approvals::Ask, None)))));
    use crate::crew::model::Routing;
    assert!(matches!(send("/routing fixed")?, Some(Action::Command(Command::Routing(Routing::Fixed)))));
    assert!(matches!(send("/routing auto")?, Some(Action::Command(Command::Routing(Routing::Auto)))));
    assert!(matches!(send("/routing")?, Some(Action::Command(Command::Routing(Routing::Auto)))));
    assert!(matches!(send("/model @tester fixture-model")?,
        Some(Action::Command(Command::PickedRole(Role::Tester, spec, _))) if spec.model == "fixture-model"));
    assert!(send("/effort high")?.is_some());
    let error = send("/bogus").err().unwrap().to_string();
    assert_eq!(error, "unknown command /bogus");
    Ok(())
}

#[test]
fn crew_input_error_line_and_focus_work_at_four_sizes() -> anyhow::Result<()> {
    let mut fx = fx();
    crew_fixture(&mut fx, "Focus fixture")?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    type_str(&mut fx.app, "/bogus");
    fx.app.on_key(code(KeyCode::Enter));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("unknown command /bogus") && out.contains("/bogus"), "{w}x{h}\n{out}");
    }
    fx.app.on_key(code(KeyCode::Tab));
    assert!(render(&mut fx.app, 120, 30).contains("tab Input"));
    fx.app.on_key(ch('4'));
    assert!(render(&mut fx.app, 120, 30).contains("Last task"));
    fx.app.on_key(ch('1'));
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_str(&mut fx.app, "@exe");
    fx.app.on_key(code(KeyCode::Tab));
    assert!(render(&mut fx.app, 120, 30).contains("@executor "));
    Ok(())
}

#[test]
fn crew_question_card_names_the_role_and_answers_through_the_inbox() -> anyhow::Result<()> {
    use crate::crew::db;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Card fixture")?;
    let asking = json!({"role":"executor","task":null,"text":"Build it","followup":false});
    crew_wait(&fx, &sid, json!({"Question":{"id":0,"asking":asking,"text":"Which format?","options":["json","toml"],
        "sensitive":true,"at_limit":false}}), ("ask_user", "Which format?", json!({"options":["json","toml"]})))?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        for text in ["Executor asks · via Coordinator", "1 json", "2 toml", "Answer"] {
            assert!(out.contains(text), "{text} at {w}x{h}\n{out}");
        }
        if h > 8 { assert!(out.contains("Which format?"), "{w}x{h}\n{out}"); }
    }
    // Text in the input keeps the focus away from the card.
    type_str(&mut fx.app, "x");
    fx.app.on_key(code(KeyCode::Backspace));
    fx.app.on_key(ch('2'));
    wait_for(|| Ok(db::events(&fx.app.ctx.store.conn, &sid)?.iter().any(|e| e.kind == "answer" && e.text == "toml")))?;
    fx.app.shutdown();
    Ok(())
}

#[test]
fn crew_question_card_takes_typed_answers_only_with_text_in_the_input() -> anyhow::Result<()> {
    use super::console::Action;
    use crate::crew::engine::Command;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Typed fixture")?;
    let id = crew_wait(&fx, &sid, json!({"User":{"id":0,"continuation":{"role":"coordinator","task":null,"text":"Go","followup":false}}}),
        ("ask_user", "Confirm scope?", json!({"options":null})))?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    assert!(console.key(&fx.app.ctx, ch('1'))?.is_none(), "no options: a digit is typed");
    for c in "yes".chars() { console.key(&fx.app.ctx, ch(c))?; }
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
        Some(Action::Reply(Command::Answer(text), reply)) if text == "1yes" && reply == id));
    Ok(())
}

#[test]
fn crew_long_permission_allows_immediate_choice_and_readable_scroll() -> anyhow::Result<()> {
    use super::console::{Action, Console};
    use crate::crew::engine::Command;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Long approval")?;
    let request = (0..20).map(|i| format!("argument {i} {}", "x".repeat(12))).collect::<Vec<_>>().join("\n");
    let id = crew_wait(&fx, &sid, json!({"Permission":{"id":0,"request":"long","description":request}}),
        ("permission", &request, json!(null)))?;
    fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid, false)?));
    let frame = render(&mut fx.app, 60, 24);
    assert!(frame.contains(" 1 │ argument 0") && !frame.contains("argument 19"), "{frame}");
    assert!(frame.contains("↑↓ Scroll"), "{frame}");
    let key = |fx: &mut Fx, key| {
        let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
        console.key(&fx.app.ctx, code(key))
    };
    // Defaults to Deny, and Allow is immediately selectable without scrolling through every row.
    assert!(matches!(key(&mut fx, KeyCode::Enter)?, Some(Action::Reply(Command::Permission(false), reply)) if reply == id));
    assert!(key(&mut fx, KeyCode::Right)?.is_none());
    // Selected action must still be rendered before Enter confirms it.
    assert!(key(&mut fx, KeyCode::Enter)?.is_none());
    render(&mut fx.app, 60, 24);
    assert!(matches!(key(&mut fx, KeyCode::Enter)?, Some(Action::Reply(Command::Permission(true), reply)) if reply == id));
    // Scrolling still reveals the end of the script.
    for _ in 0..10 {
        key(&mut fx, KeyCode::PageDown)?;
        render(&mut fx.app, 60, 24);
    }
    assert!(render(&mut fx.app, 60, 24).contains("20 │ argument 19"));
    Ok(())
}

#[test]
fn crew_confirming_allow_hides_card_without_flashing_deny() -> anyhow::Result<()> {
    use super::console::{Action, Console};
    use crate::crew::engine::Command;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "No flash")?;
    let first = crew_wait(&fx, &sid, json!({"Permission":{"id":0,"request":"r1","description":"Run check"}}),
        ("permission", "Run check", json!(null)))?;
    fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid.clone(), false)?));
    render(&mut fx.app, 120, 30);
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    console.key(&fx.app.ctx, code(KeyCode::Right))?;
    let allow_buf = render_buffer(&mut fx.app, 120, 30);
    assert!(styled_text(&allow_buf, " Allow ", super::theme::selected()));
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
        Some(Action::Reply(Command::Permission(true), reply)) if reply == first));
    console.submitted_reply(1);
    // Before DB updates, rendering must NOT flash the card back to Deny.
    let after = render_buffer(&mut fx.app, 120, 30);
    assert!(!styled_text(&after, " Deny ", super::theme::selected()), "{}", buffer_text(&after));
    assert!(!buffer_text(&after).contains("Approval · Executor"), "{}", buffer_text(&after));
    // Even after a refresh while the same permission row is still waiting in SQLite, it stays hidden.
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    console.refresh(&fx.app.ctx)?;
    let still_hidden = render(&mut fx.app, 120, 30);
    assert!(!still_hidden.contains("Approval · Executor"), "{still_hidden}");
    // A brand-new permission request appears cleanly, defaulting to Deny.
    let second = crew_wait(&fx, &sid, json!({"Permission":{"id":0,"request":"r2","description":"Second check"}}),
        ("permission", "Second check", json!(null)))?;
    assert_ne!(first, second);
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    console.refresh(&fx.app.ctx)?;
    let next_buf = render_buffer(&mut fx.app, 120, 30);
    assert!(buffer_text(&next_buf).contains("Second check") && styled_text(&next_buf, " Deny ", super::theme::selected()));
    Ok(())
}

#[test]
fn crew_long_script_approval_renders_summary_header_and_gutter() -> anyhow::Result<()> {
    use super::console::Console;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Script approval")?;
    let home = fx.app.ctx.paths.home.display().to_string();
    let body = (1..=12).map(|i| format!("echo step_{i}")).collect::<Vec<_>>().join("\n");
    let description = format!("Read-only hardware check\nin {home}/work\nBypassSandbox: true\n\n{body}");
    crew_wait(&fx, &sid, json!({"Permission":{"id":0,"request":"script","description":description}}),
        ("permission", &description, json!(null)))?;
    fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid, false)?));
    let screen = render(&mut fx.app, 120, 30);
    for expected in ["Read-only hardware check", "in ~/work", "BypassSandbox: true", " 1 │ echo step_1", " 5 │ echo step_5", "1-8/15 · ↑↓ Scroll"] {
        assert!(screen.contains(expected), "missing {expected:?}\n{screen}");
    }
    Ok(())
}

#[test]
fn crew_approval_card_offers_session_read_folder_and_command_buttons() -> anyhow::Result<()> {
    use super::console::{Action, Console};
    use crate::crew::engine::Command;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Session approvals")?;
    for (waiting, label) in [
        (json!({"Permission":{"id":0,"request":"read1","path":"/tmp/ext/a.txt","description":"Read a.txt","remember_read_dir":"/tmp/ext"}}), "Always read folder"),
        (json!({"Permission":{"id":0,"request":"cmd1","description":"Check version\nddcutil --version","remember_commands":true}}), "Always for session"),
    ] {
        let id = crew_wait(&fx, &sid, waiting, ("permission", label, json!(null)))?;
        fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid.clone(), false)?));
        let initial = render(&mut fx.app, 120, 30);
        assert!(initial.contains(label), "missing {label:?}\n{initial}");
        for _ in 0..2 {
            let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
            console.key(&fx.app.ctx, code(KeyCode::Right))?;
        }
        let chosen = render_buffer(&mut fx.app, 120, 30);
        assert!(styled_text(&chosen, &format!(" {label} "), super::theme::selected()), "{}", buffer_text(&chosen));
        let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
        assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
            Some(Action::Reply(Command::AlwaysPermission, reply)) if reply == id));
    }
    Ok(())
}

#[test]
fn crew_diff_explains_untracked_outside_edit_without_promising_undo() -> anyhow::Result<()> {
    use super::console::Console;
    use crate::crew::{changes::Tracker, db, model::Changes};
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Untracked diff")?;
    let outside = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let file = outside.path().join("auto_edited.txt");
    std::fs::write(&file, "edited in auto without approval\n")?;
    let mut tracker = Tracker::new(Changes::Snapshots, cwd.path(), &fx.app.ctx.paths.data_dir, &sid, &[], (50, 5))?;
    db::add_tasks(&fx.app.ctx.store.conn, &sid, &[crate::crew::model::TaskInput {
        title: "Auto edit".into(), details_md: String::new(), verify_md: "ok".into(),
    }])?;
    let task = db::tasks(&fx.app.ctx.store.conn, &sid)?[0].id;
    tracker.begin_task(task, "Auto edit")?;
    tracker.observe_edit(task, &file)?;
    tracker.end_task(task, true)?;
    fx.app.ctx.store.conn.execute(
        "UPDATE crews SET changes_mode='snapshots', status='done', tracked_json=?2 WHERE session_id=?1",
        rusqlite::params![sid, serde_json::to_string(&tracker)?],
    )?;
    fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid, false)?));
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(ch('3'));
    for _ in 0..20 {
        let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
        if !console.poll_diff(&fx.app.ctx.paths.data_dir) { break; }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    fx.app.on_key(code(KeyCode::Down));
    for _ in 0..20 {
        let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
        if !console.poll_diff(&fx.app.ctx.paths.data_dir) { break; }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let screen = render(&mut fx.app, 120, 30);
    assert!(screen.contains("untracked · no undo"), "{screen}");
    assert!(screen.contains("No pre-edit snapshot") && screen.contains("Diff and undo are unavailable"), "{screen}");
    assert!(!screen.contains("u undo file"), "{screen}");
    Ok(())
}

#[test]
fn crew_question_keeps_a_message_draft_and_submits_a_literal_slash_answer() -> anyhow::Result<()> {
    use super::console::{Action, Console};
    use crate::crew::engine::Command;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Answer draft")?;
    let mut console = Console::open(&fx.app.ctx, sid.clone(), false)?;
    console.restore_draft("Draft for the Coordinator");
    let waiting = || json!({"Question":{"id":0,"asking":{"role":"executor"},"text":"Which path?","options":[]}});
    let id = crew_wait(&fx, &sid, waiting(), ("ask_user", "Which path?", json!(null)))?;
    console.refresh(&fx.app.ctx)?;
    assert!(console.key(&fx.app.ctx, code(KeyCode::Enter))?.is_none());
    for c in "/usr/local/bin".chars() { console.key(&fx.app.ctx, ch(c))?; }
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
        Some(Action::Reply(Command::Answer(answer), request)) if answer == "/usr/local/bin" && request == id));
    console.key(&fx.app.ctx, code(KeyCode::F(4)))?;
    for c in "/pause".chars() { console.key(&fx.app.ctx, ch(c))?; }
    assert!(console.key(&fx.app.ctx, code(KeyCode::Enter))?.is_none());
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?, Some(Action::Command(Command::Pause))));
    console.submitted(1);
    let next = crew_wait(&fx, &sid, waiting(), ("ask_user", "New question", json!(null)))?;
    assert_ne!(id, next);
    console.refresh(&fx.app.ctx)?;
    assert!(console.key(&fx.app.ctx, code(KeyCode::Enter))?.is_none());
    fx.app.ctx.store.conn.execute("UPDATE crews SET status='running' WHERE session_id=?1", [&sid])?;
    console.refresh(&fx.app.ctx)?;
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
        Some(Action::Command(Command::Message(text))) if text == "Draft for the Coordinator"));
    Ok(())
}

#[test]
fn crew_question_options_scroll_and_hidden_digits_do_not_submit() -> anyhow::Result<()> {
    use super::console::{Action, Console};
    use crate::crew::engine::Command;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Options")?;
    let options = (1..=10).map(|i| format!("Option {i} with a long label to force separate rows")).collect::<Vec<_>>();
    let id = crew_wait(&fx, &sid, json!({"Question":{"id":0,"asking":{"role":"executor"},"text":"Choose an option","options":options}}),
        ("ask_user", "Choose an option", json!(null)))?;
    fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid, false)?));
    let first = render(&mut fx.app, 50, 8);
    assert!(!first.contains("0 Option 10"), "{first}");
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    assert!(console.key(&fx.app.ctx, ch('0'))?.is_none());
    for _ in 0..22 {
        let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
        console.key(&fx.app.ctx, code(KeyCode::Down))?;
        render(&mut fx.app, 50, 8);
    }
    let frame = render(&mut fx.app, 50, 8);
    assert!(frame.contains("0 Option 10") && frame.contains("F1 Keys") && frame.contains("esc Back"), "{frame}");
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    assert!(matches!(console.key(&fx.app.ctx, ch('0'))?,
        Some(Action::Reply(Command::Answer(text), reply)) if text == options[9] && reply == id));
    Ok(())
}

#[test]
fn crew_wrapped_question_option_requires_every_row_before_submission() -> anyhow::Result<()> {
    use super::console::{Action, Console};
    use crate::crew::engine::Command;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Wrapped option")?;
    let option = format!("Use this option {}only after the user checks the result", "with additional details ".repeat(4));
    let id = crew_wait(&fx, &sid, json!({"Question":{"id":0,"asking":{"role":"executor"},"text":"Choose","options":[option]}}),
        ("ask_user", "Choose", json!(null)))?;
    fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid, false)?));
    let press = |fx: &mut Fx, key| {
        let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
        console.key(&fx.app.ctx, code(key))
    };
    let mut screen = render(&mut fx.app, 50, 8);
    for _ in 0..10 {
        if screen.contains("1 Use this option") { break; }
        press(&mut fx, KeyCode::Down)?;
        screen = render(&mut fx.app, 50, 8);
    }
    assert!(screen.contains("1 Use this option") && !screen.contains("the result"), "{screen}");
    assert!(press(&mut fx, KeyCode::Char('1'))?.is_none());
    for _ in 0..10 {
        if screen.contains("the result") { break; }
        press(&mut fx, KeyCode::Down)?;
        screen = render(&mut fx.app, 50, 8);
    }
    assert!(screen.contains("the result"), "{screen}");
    assert!(matches!(press(&mut fx, KeyCode::Char('1'))?,
        Some(Action::Reply(Command::Answer(text), reply)) if reply == id && text == option));
    Ok(())
}

#[test]
fn crew_one_row_approval_names_the_selected_action_before_confirming() -> anyhow::Result<()> {
    use super::console::{Action, Console};
    use crate::crew::engine::Command;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "One row approval")?;
    let id = crew_wait(&fx, &sid, json!({"Permission":{"id":0,"request":"file","description":"Edit sample","remember_path":true}}),
        ("permission", "Edit sample", json!(null)))?;
    fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid, false)?));
    let press = |fx: &mut Fx, key| {
        let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
        console.key(&fx.app.ctx, code(key))
    };
    let initial = render(&mut fx.app, 50, 5);
    assert!(initial.contains("Deny · Approval") && initial.contains("Edit sample"), "{initial}");
    press(&mut fx, KeyCode::Right)?;
    assert!(press(&mut fx, KeyCode::Enter)?.is_none());
    let allow = render(&mut fx.app, 50, 5);
    assert!(allow.contains("Allow · Approval"), "{allow}");
    press(&mut fx, KeyCode::Right)?;
    assert!(press(&mut fx, KeyCode::Enter)?.is_none());
    let always = render(&mut fx.app, 50, 5);
    assert!(always.contains("Always for this path · Approval"), "{always}");
    assert!(matches!(press(&mut fx, KeyCode::Enter)?,
        Some(Action::Reply(Command::AlwaysPermission, reply)) if reply == id));
    Ok(())
}

#[test]
fn crew_approval_with_unknown_scope_only_offers_deny() -> anyhow::Result<()> {
    use super::console::{Action, Console};
    use crate::crew::engine::Command;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Unknown permission")?;
    let id = crew_wait(&fx, &sid, json!({"Permission":{"id":0,"request":"unknown","scope_unknown":true,"description":"Edit"}}),
        ("permission", "Edit", json!(null)))?;
    fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid, false)?));
    let screen = render(&mut fx.app, 120, 30);
    assert!(screen.contains("the agent did not say what it wants to change") && !screen.contains("Allow"), "{screen}");
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    assert!(console.key(&fx.app.ctx, code(KeyCode::Right))?.is_none());
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
        Some(Action::Reply(Command::Permission(false), reply)) if reply == id));
    Ok(())
}

#[test]
fn opening_a_crew_cancels_the_orphaned_approval_and_shows_the_restart_in_chat() -> anyhow::Result<()> {
    use crate::crew::db;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Orphaned approval")?;
    crew_catalog_fixture(&mut fx);
    fx.app.crew_mock = None;
    let id = crew_wait(&fx, &sid, json!({"Permission":{"id":0,"request":"old","description":"Edit sample"}}),
        ("permission", "Edit sample", json!(null)))?;
    let turn = json!({"role":"executor","key":"t1","text":"Edit sample","followup":false,
        "event_id":1,"consumed":1,"approvals":"ask","tools":{},"driver_id":"old-process"});
    fx.app.ctx.store.conn.execute(
        "UPDATE crews SET runtime_json=json_set(runtime_json,'$.fixture',NULL,'$.active',json(?2)) WHERE session_id=?1",
        rusqlite::params![sid, turn.to_string()])?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let screen = render(&mut fx.app, 120, 30);
    assert!(matches!(fx.app.screen, Screen::Console(_)), "{screen}");
    assert!(screen.contains("starts again when you resume") && !screen.contains("Approval · Executor"), "{screen}");
    assert!(!fx.app.crew_host.contains(&sid));
    assert_eq!(db::inbox_result(&fx.app.ctx.store.conn, &sid, id)?.0, "cancelled");
    assert!(!db::events(&fx.app.ctx.store.conn, &sid)?.iter().any(|event| event.kind == "permission_answer"));
    Ok(())
}

#[test]
fn crew_edit_preview_keeps_header_like_content_and_counts_it() -> anyhow::Result<()> {
    use super::console::Console;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Edit preview")?;
    for (edit, tool) in [
        (json!({"tool":"Edit","text_edit":{"old":"-- old text","new":"++ new text"}}), "Edit"),
        (json!({"tool":"apply_patch","patch":"--- a/sample\n+++ b/sample\n@@ -1 +1 @@\n--- old text\n+++ new text"}), "apply_patch"),
    ] {
        crew_wait(&fx, &sid, json!({"Permission":{"id":0,"request":"edit","path":"sample","edit":edit,"description":tool}}),
            ("permission", "Edit sample", json!(null)))?;
        fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid.clone(), false)?));
        let screen = render(&mut fx.app, 120, 30);
        for expected in [format!("{tool} sample  +1  −1"), "--- old text".into(), "+++ new text".into()] {
            assert!(screen.contains(&expected), "{expected}: {screen}");
        }
        assert!(!screen.contains("--- a/sample") && !screen.contains("+++ b/sample"), "{screen}");
    }
    Ok(())
}

#[test]
fn crew_approval_card_defaults_to_deny_and_never_takes_letters() -> anyhow::Result<()> {
    use super::console::Action;
    use crate::crew::engine::Command;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Approval fixture")?;
    let id = crew_wait(&fx, &sid, json!({"Permission":{"id":0,"request":"r1","path":"src/lib.rs"}}),
        ("permission", "Write file", json!(1)))?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let buffer = render_buffer(&mut fx.app, w, h);
        let out = buffer_text(&buffer);
        assert!(styled_text(&buffer, " Deny ", super::theme::selected()), "{out}");
        for text in ["! Approval", "Deny", "Allow"] {
            assert!(out.contains(text), "{text} at {w}x{h}\n{out}");
        }
        if w >= 60 && h > 8 { assert!(out.contains("Approval · Executor"), "{w}x{h}\n{out}"); }
        if w >= 120 { assert!(out.contains("Write file") && out.contains("src/lib.rs"), "{w}x{h}\n{out}"); }
    }
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    for c in "allow this".chars() { assert!(console.key(&fx.app.ctx, ch(c))?.is_none(), "{c}"); }
    for _ in 0..10 { console.key(&fx.app.ctx, code(KeyCode::Backspace))?; }
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
        Some(Action::Reply(Command::Permission(false), reply)) if reply == id));
    console.key(&fx.app.ctx, code(KeyCode::Right))?;
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let Screen::Console(console) = &fx.app.screen else { unreachable!() };
        let _ = console;
        assert!(styled_text(&render_buffer(&mut fx.app, w, h), " Allow ", super::theme::selected()), "{w}x{h}");
    }
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
        Some(Action::Reply(Command::Permission(true), reply)) if reply == id));
    console.key(&fx.app.ctx, code(KeyCode::Left))?;
    assert!(console.key(&fx.app.ctx, code(KeyCode::Enter))?.is_none());
    render(&mut fx.app, 50, 30);
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?, Some(Action::Reply(Command::Permission(false), _))));
    Ok(())
}

/// A running mock crew in the app's host: its Coordinator turn sleeps, so it stays visible.
fn hosted_sleeping_crew(fx: &mut Fx, title: &str) -> anyhow::Result<String> {
    use crate::crew::{config::CrewConfig, driver::{DriverEvent, mock::Script}, engine::{Command, Engine, NewCrew}, model::{Changes, Role}};
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    let paths = fx.app.ctx.paths.clone();
    let script = Script(std::collections::BTreeMap::from([(Role::Coordinator, vec![vec![DriverEvent::SleepMs { ms: 120_000 }]])]));
    let engine = Engine::create(Store::open(&paths.db)?, paths,
        CrewConfig { changes: Changes::Off, ..CrewConfig::default() }, script.clone(), NewCrew {
            title, goal: "Keep running", folder: fx.dir.path(), preset: "default", extra: &[], bypass_confirmation: None,
        })?;
    let sid = engine.id().to_owned();
    fx.app.crew_mock = Some(script);
    fx.app.crew_host.start(engine, Command::Run)?;
    fx.app.reload();
    Ok(sid)
}

/// Pages through the Roles details until a screen satisfies `found`, then goes back to the top.
fn roles_page(app: &mut App, w: u16, h: u16, found: impl Fn(&str) -> bool) -> bool {
    let mut seen = false;
    for _ in 0..30 {
        seen = found(&render(app, w, h));
        if seen { break; }
        app.on_key(code(KeyCode::PageDown));
    }
    for _ in 0..30 { app.on_key(code(KeyCode::PageUp)); }
    seen
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn quit_with_a_running_crew_asks_then_pauses_or_cancels() -> anyhow::Result<()> {
    let mut fx = fx();
    let sid = hosted_sleeping_crew(&mut fx, "Sleeping crew")?;
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("◐"), "{w}x{h}:\n{out}");
    }
    fx.app.on_key(ch('q'));
    assert!(!fx.app.quit && matches!(fx.app.dialog, Some(Dialog::QuitRunning)));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("Quit") || h < 12, "{w}x{h}:\n{out}");
    }
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("crew Sleeping crew") && out.contains("Stop all and quit"), "{out}");
    fx.app.on_key(code(KeyCode::Esc));
    assert!(fx.app.dialog.is_none() && !fx.app.quit && fx.app.crew_host.contains(&sid));
    fx.app.on_key(ch('q'));
    fx.app.on_key(ch('k'));
    assert!(!fx.app.quit, "quits once the crew is paused");
    wait_until("crew pause and quit", || { fx.app.tick(); fx.app.quit });
    fx.app.shutdown();
    assert_eq!(crate::crew::db::crew(&Store::open(&fx.app.ctx.paths.db)?.conn, &sid)?.status, "paused");
    Ok(())
}

#[test]
fn k_on_a_crew_row_stops_it_after_confirmation() -> anyhow::Result<()> {
    let mut fx = fx();
    let sid = hosted_sleeping_crew(&mut fx, "Sleeping crew")?;
    fx.app.sel = fx.app.sessions.iter().position(|s| s.id == sid).unwrap();
    fx.app.on_key(ch('k'));
    assert!(matches!(&fx.app.dialog, Some(Dialog::StopCrew { sid: s }) if *s == sid));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("Stop crew") || h < 12, "{w}x{h}:\n{out}");
    }
    fx.app.on_key(ch('n'));
    assert!(fx.app.dialog.is_none() && fx.app.crew_host.contains(&sid));
    assert_eq!(crate::crew::db::crew(&fx.app.ctx.store.conn, &sid)?.status, "running");
    fx.app.on_key(ch('k'));
    fx.app.on_key(ch('y'));
    wait_until("crew stop", || { fx.app.tick(); !fx.app.crew_host.is_running() });
    assert_eq!(crate::crew::db::crew(&fx.app.ctx.store.conn, &sid)?.status, "stopped");
    Ok(())
}

#[test]
fn crew_notifications_are_off_by_default_and_a_missing_program_is_ignored() -> anyhow::Result<()> {
    use super::crew_notify::Notifier;
    assert!(!crate::crew::config::CrewConfig::default().notify);
    let mut fx = fx();
    let sid = hosted_sleeping_crew(&mut fx, "Sleeping crew")?;
    fx.app.shutdown();
    let db = &fx.app.ctx.store.conn;
    let log = fx.dir.path().join("notified");
    let program = fx.dir.path().join("fake-notify-send");
    std::fs::write(&program, format!("#!/bin/sh\necho \"$@\" >> {}\n", log.display()))?;
    std::fs::set_permissions(&program, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    let set = |status: &str| db.execute("UPDATE crews SET status=?2 WHERE session_id=?1", rusqlite::params![sid, status]);
    // Disabled: nothing is read or sent.
    let mut off = Notifier::with_program(&program);
    set("running")?;
    off.observe(db, false)?;
    set("waiting")?;
    off.observe(db, false)?;
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(!log.exists());
    // Enabled: the first call only records, a change to waiting or done notifies.
    let mut on = Notifier::with_program(&program);
    set("running")?;
    on.observe(db, true)?;
    set("waiting")?;
    on.observe(db, true)?;
    wait_until("notification", || std::fs::read_to_string(&log).is_ok_and(|text| text.contains("needs you") && text.contains("Sleeping crew")));
    // Stall pauses notify; a pause by the user does not.
    let pause = |cause: serde_json::Value| -> anyhow::Result<()> {
        crate::crew::db::event(db, &sid, crate::crew::db::EventInput { kind: "paused", role: None, task: None, parent: None,
            text: "paused", payload: cause })?;
        set("paused")?;
        Ok(())
    };
    for (cause, text) in [(serde_json::Value::Null, "paused by you"), (serde_json::json!({"cause":"stall"}), "paused: stalled")] {
        set("running")?;
        on.observe(db, true)?;
        pause(cause)?;
        on.observe(db, true)?;
        if text != "paused by you" {
            wait_until("pause notification", || std::fs::read_to_string(&log).is_ok_and(|log| log.contains(text)));
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(std::fs::read_to_string(&log)?.matches("frag crew paused").count(), 1);
    // A missing program never fails.
    let mut missing = Notifier::with_program("/nonexistent/notify-send");
    set("running")?;
    missing.observe(db, true)?;
    set("done")?;
    missing.observe(db, true)?;
    std::thread::sleep(std::time::Duration::from_millis(100));
    Ok(())
}

#[test]
fn enter_on_a_native_session_continues_it_as_a_crew_seeded_from_its_history() -> anyhow::Result<()> {
    use crate::crew::{driver::{DriverEvent, mock::Script}, model::Role};
    let mut fx = fx();
    let fake = crew_catalog_fixture(&mut fx);
    fx.app.ctx.cfg.crew.changes = crate::crew::model::Changes::Off;
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    let mut tool = item("3", ItemKind::Tool, "", false);
    tool.text = None;
    tool.tool = Some(ToolCall { call_id: "c1".into(), name: "Bash".into(), input: "{}".into(), marker: "Bash ls".into(), ..Default::default() });
    let segment = seg(&fx.app.ctx.store, AgentKind::Claude, "a1", "/nonexistent/a1.jsonl", fx.dir.path().to_str().unwrap(), "Fix the pelican bug", vec![
        item("1", ItemKind::User, "find the pelican bug", true), item("2", ItemKind::Assistant, "looking at it now", false), tool,
        item("4", ItemKind::User, "thanks, next", true), item("5", ItemKind::Assistant, "done", false)]);
    let old = fx.app.ctx.store.ensure_session_for_segment(&segment)?;
    let before = (fx.app.ctx.store.session(&old)?.updated_at, fx.app.ctx.store.session_items(&old, true)?.len());
    fx.app.crew_mock = Some(Script(std::collections::BTreeMap::from([(Role::Coordinator,
        vec![vec![DriverEvent::Message("Picked it up".into())]])])));
    fx.app.reload();
    fx.app.sel = fx.app.sessions.iter().position(|s| s.id == old).unwrap();
    let crews = |fx: &Fx| fx.app.ctx.store.conn.query_row("SELECT COUNT(*) FROM crews", [], |r| r.get::<_, i64>(0));
    // Enter opens the dialog first: nothing exists or runs until it is confirmed, esc leaves no trace.
    fx.app.on_key(code(KeyCode::Enter));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("Continue as crew") && out.contains("Coordinator") && out.contains("enter Continue"), "{w}x{h}:\n{out}");
    }
    let out = render(&mut fx.app, 160, 40);
    for text in ["From", "Fix the pelican bug", "Claude · 2 prompts · native session a1",
        "The crew starts with the history of this session from frag", "▌ Coordinator", "Folder      ~"] {
        assert!(out.contains(text), "{text}:\n{out}");
    }
    fx.app.on_key(code(KeyCode::Esc));
    assert!(fx.app.dialog.is_none() && matches!(fx.app.screen, Screen::List));
    assert_eq!(crews(&fx)?, 0);
    // The Coordinator row has the focus: its model is changed before the first turn.
    fx.app.on_key(code(KeyCode::Enter));
    assert!(matches!(fx.app.dialog, Some(Dialog::CrewNew(_))), "{:?}", fx.app.msg.as_ref().map(|message| &message.text));
    settle_catalogs(&mut fx.app);
    assert!(!fake.calls.lock().unwrap().is_empty());
    fx.app.on_key(ch('m'));
    type_str(&mut fx.app, "opus");
    fx.app.on_key(code(KeyCode::Enter));
    assert!(render(&mut fx.app, 160, 40).contains("Effort for Coordinator · Claude"));
    fx.app.on_key(code(KeyCode::Enter));
    assert_eq!(crews(&fx)?, 0);
    fx.app.on_key(code(KeyCode::Enter));
    settle_crew_start(&mut fx.app);
    let Screen::Console(console) = &fx.app.screen else { panic!("expected the crew console") };
    let sid = console.sid.clone();
    assert!(fx.app.pending.is_none() && fx.app.dialog.is_none());
    let roles = crate::crew::db::crew(&fx.app.ctx.store.conn, &sid)?.roles;
    assert_eq!(roles[&Role::Coordinator].as_ref().unwrap().model, "opus");
    let db = Store::open(&fx.app.ctx.paths.db)?;
    assert_eq!(db.session(&sid)?.title, "Continue: Fix the pelican bug");
    let first = |db: &Store| db.conn.query_row("SELECT i.text FROM items i JOIN segments s ON s.id=i.segment_id
        JOIN crew_roles r ON r.role_session_id=s.session_id WHERE r.session_id=?1 AND r.role=?2 AND i.kind='user'
        ORDER BY i.ord LIMIT 1", rusqlite::params![sid, Role::Coordinator.to_string()], |r| r.get::<_, String>(0));
    wait_until("coordinator turn", || first(&Store::open(&fx.app.ctx.paths.db).unwrap()).is_ok());
    let prompt = first(&db)?;
    assert!(prompt.contains("User: find the pelican bug") && prompt.contains("Assistant: looking at it now")
        && prompt.contains("Tool: Bash ls") && prompt.contains(&old), "{prompt}");
    assert!(prompt.len() <= crate::crew::transcript::SEED_BUDGET, "{}", prompt.len());
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("Continue: Fix") || out.contains("Message"), "{w}x{h}:\n{out}");
    }
    assert!(render(&mut fx.app, 120, 30).contains(&format!("Continues {}", &old[..old.len().min(12)])));
    fx.app.shutdown();
    let db = Store::open(&fx.app.ctx.paths.db)?;
    assert_eq!((db.session(&old)?.updated_at, db.session_items(&old, true)?.len()), before);
    // A long history is cut to the budget and says what it left out.
    let seg = db.conn.query_row("SELECT id FROM segments WHERE session_id=?1 LIMIT 1", [&old], |r| r.get::<_, String>(0))?;
    for n in 0..400 {
        db.conn.execute("INSERT INTO items(segment_id,ord,turn,kind,text,chars,io_chars,source_ref)
            VALUES(?1,?2,9,'user',?3,1,0,?4)", rusqlite::params![seg, 1000 + n, format!("line {n} {}", "x".repeat(200)), format!("long:{n}")])?;
    }
    let seed = crate::crew::transcript::history_seed(&db.conn, &old, 16 * 1024)?.unwrap();
    assert!(seed.len() <= 16 * 1024 && seed.contains("older lines omitted") && seed.contains("line 399"), "{}", seed.len());
    Ok(())
}

#[test]
fn crew_allow_choice_never_carries_over_to_another_approval_card() -> anyhow::Result<()> {
    use super::console::Action;
    use crate::crew::engine::Command;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Carry fixture")?;
    let first = crew_wait(&fx, &sid, json!({"Permission":{"id":0,"request":"r1","path":"a.rs"}}), ("permission", "Write a", json!(1)))?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    render(&mut fx.app, 50, 8);
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    console.key(&fx.app.ctx, code(KeyCode::Right))?;
    for c in "typing".chars() { console.key(&fx.app.ctx, ch(c))?; }
    let second = crew_wait(&fx, &sid, json!({"Permission":{"id":0,"request":"r2","path":"b.rs"}}), ("permission", "Write b", json!(1)))?;
    assert_ne!(first, second);
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    console.refresh(&fx.app.ctx)?;
    render(&mut fx.app, 50, 8);
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    for _ in 0..6 { console.key(&fx.app.ctx, code(KeyCode::Backspace))?; }
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
        Some(Action::Reply(Command::Permission(false), id)) if id == second));
    console.key(&fx.app.ctx, code(KeyCode::Right))?;
    assert!(console.key(&fx.app.ctx, code(KeyCode::Enter))?.is_none());
    render(&mut fx.app, 50, 8);
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
        Some(Action::Reply(Command::Permission(true), id)) if id == second));
    Ok(())
}

#[test]
fn crew_roles_show_waiting_for_the_role_that_waits_on_you() -> anyhow::Result<()> {
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Waiting fixture")?;
    crew_wait(&fx, &sid, json!({"User":{"id":0,"continuation":{"role":"coordinator","task":null,"text":"Go","followup":false}}}),
        ("ask_user", "Confirm scope?", json!({"options":null})))?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("waiting"), "{out}");
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(ch('4'));
    let out = render(&mut fx.app, 120, 30);
    // The table row and the State detail both say that the Coordinator waits for you, not that it is idle.
    assert!(out.lines().any(|line| line.contains("▌ Coordinator  Claude") && line.contains("? asks")), "{out}");
    assert!(out.lines().any(|line| line.contains("│ State ") && line.contains("? asks")), "{out}");
    Ok(())
}

#[test]
fn crew_roles_render_context_and_unknown_at_four_sizes() -> anyhow::Result<()> {
    use super::console::Console;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Context fixture")?;
    fx.app.ctx.store.conn.execute(
        "UPDATE crews SET runtime_json=json_set(runtime_json,'$.role_context',json(?2)) WHERE session_id=?1",
        (&sid, r#"{"coordinator":{"input":339,"window":1000}}"#),
    )?;
    fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid, false)?));
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(ch('4'));
    for (width, height) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, width, height);
        assert!(out.contains("Message"), "{out}");
        if width == 160 {
            assert!(out.lines().any(|line| line.contains("Coordinator") && line.contains("34%")), "{out}");
            assert!(out.lines().any(|line| line.contains("Planner") && line.contains("—") && !line.contains('%')), "{out}");
        }
        assert!(roles_page(&mut fx.app, width, height, |out| out.contains("0 turns · context 34%")), "{width}x{height}\n{out}");
    }
    assert!(roles_page(&mut fx.app, 36, 8, |out| out.lines().any(|line| line.contains("Context") && line.contains("34%"))));
    fx.app.on_key(code(KeyCode::Down));
    for (width, height) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        assert!(roles_page(&mut fx.app, width, height, |out| out.contains("0 turns · context —")), "{width}x{height}");
    }
    Ok(())
}

#[test]
fn crew_roles_display_the_prompt_source_at_narrow_and_wide_sizes() -> anyhow::Result<()> {
    use super::console::Console;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Prompt fixture")?;
    fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid, false)?));
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(ch('4'));
    let dir = fx.app.ctx.paths.config_dir.join("roles");
    let file = dir.join("coordinator.md");
    std::fs::create_dir_all(dir)?;
    for (contents, expected) in [
        ("<!-- reference only -->", "built-in"),
        ("<!-- reference only -->\nExtra instructions", "roles/coordinator.md"),
    ] {
        std::fs::write(&file, contents)?;
        // The source is read on refresh, also after the prompt editor closes.
        let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
        console.refresh(&fx.app.ctx)?;
        for (width, height) in [(160, 8), (120, 30), (60, 16), (50, 30), (36, 30), (36, 8)] {
            // 16 cells are left for the value there: the file name stays.
            let expected = if width == 36 && height == 30 { expected.trim_start_matches("roles") } else { expected };
            assert!(roles_page(&mut fx.app, width, height, |out| out.lines().any(|line| line.contains("Prompt ")
                && line.trim_end_matches([' ', '│']).trim_end_matches("p Edit").trim_end().ends_with(expected))),
                "{width}x{height} {expected}\n{}", render(&mut fx.app, width, height));
        }
    }
    Ok(())
}

#[test]
fn crew_draft_survives_leaving_the_console() -> anyhow::Result<()> {
    let mut fx = fx();
    crew_fixture(&mut fx, "Draft fixture")?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    type_str(&mut fx.app, "half a thought");
    fx.app.on_key(code(KeyCode::Esc));
    assert!(matches!(fx.app.screen, Screen::List));
    fx.app.on_key(code(KeyCode::Enter));
    assert!(render(&mut fx.app, 120, 30).contains("half a thought"));
    Ok(())
}

#[test]
fn crew_roles_keeps_the_prompt_path_at_36x8_with_a_wrapped_draft() -> anyhow::Result<()> {
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Prompt fixture")?;
    fx.app.screen = Screen::Console(Box::new(super::console::Console::open(&fx.app.ctx, sid, false)?));
    type_str(&mut fx.app, "First visible draft line continues with a tail");
    let dir = fx.app.ctx.paths.config_dir.join("roles");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("coordinator.md"), "Extra instructions")?;
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(ch('4'));
    let path = |out: &str| out.lines().any(|line| line.contains("Prompt ") && line.trim_end().ends_with("roles/coordinator.md"));
    assert!(roles_page(&mut fx.app, 36, 8, path));
    let out = render(&mut fx.app, 36, 8);
    assert!(out.lines().any(|line| line.contains("First visible draft")));
    assert!(out.lines().any(|line| line.contains("with a tail") && !line.contains("First visible draft")));
    Ok(())
}

#[test]
fn crew_preset_save_asks_before_overwriting_a_preset() -> anyhow::Result<()> {
    use super::console::Action;
    let mut fx = fx();
    crew_fixture(&mut fx, "Preset fixture")?;
    fx.app.ctx.cfg.crew.presets.insert("mine".into(), Default::default());
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    console.key(&fx.app.ctx, code(KeyCode::Tab))?;
    console.key(&fx.app.ctx, ch('4'))?;
    console.key(&fx.app.ctx, KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL))?;
    for c in "mine".chars() { console.key(&fx.app.ctx, ch(c))?; }
    let error = console.key(&fx.app.ctx, code(KeyCode::Enter)).err().unwrap().to_string();
    assert!(error.contains("exists"), "{error}");
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?, Some(Action::Save(name, _)) if name == "mine"));
    Ok(())
}

#[test]
fn crew_console_reloads_at_most_every_quarter_second() -> anyhow::Result<()> {
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Throttle fixture")?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    std::thread::sleep(std::time::Duration::from_millis(300));
    fx.app.tick();
    let other = Store::open(&fx.app.ctx.paths.db)?;
    other.conn.execute("UPDATE sessions SET title='Renamed once' WHERE id=?1", [&sid])?;
    fx.app.tick();
    assert!(!render(&mut fx.app, 120, 30).contains("Renamed once"), "reloaded inside the throttle window");
    std::thread::sleep(std::time::Duration::from_millis(300));
    fx.app.tick();
    assert!(render(&mut fx.app, 120, 30).contains("Renamed once"));
    Ok(())
}

#[test]
fn a_crew_that_cannot_start_leaves_no_ghost_row() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut fx = fx();
    fx.app.ctx.cfg.crew.changes = crate::crew::model::Changes::Off;
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    let segment = seg(&fx.app.ctx.store, AgentKind::Claude, "g1", "/nonexistent/g1.jsonl", fx.dir.path().to_str().unwrap(), "Ghost test",
        vec![item("1", ItemKind::User, "hello", true), item("2", ItemKind::Assistant, "hi", false)]);
    let old = fx.app.ctx.store.ensure_session_for_segment(&segment)?;
    let locks = fx.app.ctx.paths.active_sessions_dir();
    std::fs::create_dir_all(&locks)?;
    std::fs::set_permissions(&locks, std::fs::Permissions::from_mode(0o500))?;
    fx.app.crew_mock = Some(crate::crew::driver::mock::Script::default());
    fx.app.open_continue(&old)?;
    fx.app.on_key(code(KeyCode::Enter));
    settle_crew_start(&mut fx.app);
    std::fs::set_permissions(&locks, std::fs::Permissions::from_mode(0o700))?;
    assert!(matches!(&fx.app.dialog, Some(Dialog::CrewNew(form)) if form.error.is_some()));
    let crews: i64 = fx.app.ctx.store.conn.query_row("SELECT COUNT(*) FROM sessions WHERE kind='crew'", [], |r| r.get(0))?;
    assert_eq!(crews, 0);
    let rows: i64 = fx.app.ctx.store.conn.query_row("SELECT COUNT(*) FROM crews", [], |r| r.get(0))?;
    assert_eq!(rows, 0);
    Ok(())
}

#[test]
fn crew_rate_limit_shows_in_the_list_the_header_and_the_hint() -> anyhow::Result<()> {
    use super::console::Action;
    use crate::crew::{engine::{Command, clock_text}, model::Role};
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Limit fixture")?;
    crew_catalog_fixture(&mut fx);
    let reset = crate::model::now_ms() + 3 * 3_600_000;
    let set_limits = |fx: &Fx, limits: serde_json::Value| fx.app.ctx.store.conn.execute(
        "UPDATE crews SET status='paused',runtime_json=json_set(runtime_json,'$.status','paused','$.limit_pause',json('true'),'$.limits',json(?2))
         WHERE session_id=?1", rusqlite::params![sid, limits.to_string()]);
    set_limits(&fx, serde_json::json!({"executor": reset}))?;
    fx.app.reload();
    let time = clock_text(reset);
    for (w, h) in [(160, 8), (120, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains(&format!("rate limit {time}")), "{w}x{h}\n{out}");
    }
    fx.app.on_key(code(KeyCode::Enter));
    settle_catalogs(&mut fx.app);
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("rate limit"), "{w}x{h}\n{out}");
        assert!(out.contains("3 Another agent") && out.contains("Paused · Executor"), "{w}x{h}\n{out}");
    }
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains(&format!("resets at {time}")), "{out}");
    {
        let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
        for c in "/agent claude".chars() { console.key(&fx.app.ctx, ch(c))?; }
        // The limited role is the default target of /agent.
        assert!(console.key(&fx.app.ctx, code(KeyCode::Enter))?.is_none());
        let action = console.key(&fx.app.ctx, code(KeyCode::Enter))?;
        assert!(matches!(action, Some(Action::Command(Command::PickedRole(Role::Executor, spec, _))) if spec.agent == crate::model::AgentKind::Claude));
    }
    // No reset time from the agent: the list and the console say so and nothing is scheduled.
    set_limits(&fx, serde_json::json!({"executor": null}))?;
    if let Screen::Console(console) = &mut fx.app.screen {
        console.key(&fx.app.ctx, KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))?;
        console.refresh(&fx.app.ctx)?;
    }
    let out = render(&mut fx.app, 120, 30);
    assert!(out.to_lowercase().contains("reset time unknown") && out.contains("Paused · Executor"), "{out}");
    fx.app.on_key(code(KeyCode::Esc));
    fx.app.reload();
    assert!(render(&mut fx.app, 120, 30).contains("rate limit ?"));
    fx.app.shutdown();
    Ok(())
}

#[test]
fn crew_roles_tab_and_slash_commands_switch_agent_effort_and_optional_roles() -> anyhow::Result<()> {
    use crate::crew::{db, model::Role};
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Switch fixture")?;
    let fake = crew_catalog_fixture(&mut fx);
    offer_fixture_role_options(&fake);
    for agent in [&mut fx.app.ctx.cfg.agents.claude, &mut fx.app.ctx.cfg.agents.codex, &mut fx.app.ctx.cfg.agents.agy] {
        agent.default_model = "model-x".into();
        agent.default_effort = "medium".into();
    }
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(ch('4'));
    fx.app.on_key(code(KeyCode::Down));
    settle_catalogs(&mut fx.app);
    let planner = |fx: &Fx| db::crew(&fx.app.ctx.store.conn, &sid).map(|row| row.roles[&Role::Planner].clone());
    // A command can reach a hosted engine just as it ends (this crew has no script); the same command is sent again.
    fn settle(fx: &mut Fx, send: impl Fn(&mut Fx), done: impl Fn(&Fx) -> anyhow::Result<bool>) -> anyhow::Result<()> {
        for _ in 0..5 {
            send(fx);
            let until = std::time::Instant::now() + std::time::Duration::from_millis(600);
            while std::time::Instant::now() < until {
                if done(fx)? { return Ok(()); }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        anyhow::bail!("the command never applied")
    }
    let before = planner(&fx)?.unwrap().agent;
    settle(&mut fx, |fx| for key in [ch('a'), code(KeyCode::Down), code(KeyCode::Enter)] { fx.app.on_key(key); }, |fx| Ok(planner(fx)?.is_some_and(|spec| spec.agent != before)))?;
    settle(&mut fx, |fx| fx.app.on_key(ch('o')), |fx| Ok(planner(fx)?.is_none()))?;
    if let Screen::Console(console) = &mut fx.app.screen { console.refresh(&fx.app.ctx)?; }
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("Planner") && out.contains("off"), "{out}");
    settle(&mut fx, |fx| fx.app.on_key(ch('o')), |fx| Ok(planner(fx)?.is_some()))?;
    // Back in the input: /effort and /agent name the role with @role.
    fx.app.on_key(code(KeyCode::Tab));
    settle(&mut fx, |fx| {
        type_str(&mut fx.app, "/effort @reviewer high");
        fx.app.on_key(code(KeyCode::Enter));
        fx.app.on_key(code(KeyCode::Enter));
    },
        |fx| Ok(db::crew(&fx.app.ctx.store.conn, &sid)?.roles[&Role::Reviewer].as_ref().unwrap().effort == "high"))?;
    settle(&mut fx, |fx| { type_str(&mut fx.app, "/agent @tester codex"); fx.app.on_key(code(KeyCode::Enter)); fx.app.on_key(code(KeyCode::Enter)); },
        |fx| Ok(db::crew(&fx.app.ctx.store.conn, &sid)?.roles[&Role::Tester].as_ref().unwrap().agent == crate::model::AgentKind::Codex))?;
    fx.app.shutdown();
    Ok(())
}

#[test]
fn crew_chat_filter_cycles_through_roles_and_subagents() -> anyhow::Result<()> {
    use crate::crew::{db::{self, EventInput}, model::Role};
    use serde_json::{Value, json};
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Filter fixture")?;
    let add = |kind, role, parent, text, payload| db::event(&fx.app.ctx.store.conn, &sid,
        EventInput { kind, role, task: None, parent, text, payload });
    let parent = add("tool_start", Some(Role::Executor), None, "Spawn helper", json!({"name":"Task"}))?;
    let sub = add("subagent_start", Some(Role::Executor), Some(parent), "find the SQL", json!({"name":"Explore"}))?;
    add("tool_start", Some(Role::Executor), Some(sub), "grep inside", json!({"name":"Grep"}))?;
    add("message", Some(Role::Reviewer), None, "reviewer note", Value::Null)?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    fx.app.on_key(code(KeyCode::Tab));
    let folded = render(&mut fx.app, 120, 30);
    assert!(folded.contains("▸ 3 steps · 2 tools, 1 search") && !folded.contains("grep inside"), "{folded}");
    fx.app.on_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("Task") && out.contains("Explore") && out.contains("reviewer note"), "{out}");
    // Coordinator, Planner, Executor
    for _ in 0..3 { fx.app.on_key(ch('f')); }
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("Executor · f Filter") && !out.contains("reviewer note"), "{out}");
    // Tester, Reviewer, then the first subagent
    for _ in 0..3 { fx.app.on_key(ch('f')); }
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("▸ Explore · f Filter") || w < 60, "{w}x{h}\n{out}");
        assert!(out.contains("find the SQL") || h < 16 || out.contains("Explore"), "{w}x{h}\n{out}");
        assert!(!out.contains("reviewer note"), "{out}");
    }
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("grep inside") && !out.contains("Spawn helper"), "{out}");
    fx.app.on_key(ch('f'));
    assert!(render(&mut fx.app, 120, 30).contains("reviewer note"));
    Ok(())
}

/// Gives the app a live service whose values the test sets; no agent or network is used.
fn live_fixture(fx: &mut Fx) -> std::sync::Arc<crate::live::tests::Fake> {
    let fake = std::sync::Arc::new(crate::live::tests::Fake::default());
    fx.app.live = crate::live::Live::with(fake.clone());
    fake
}

/// Ticks the live service at `now` until no quota fetch runs.
fn settle_live(app: &mut App, now: i64) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    app.tick_live(now);
    while app.live.refreshing(&AgentKind::ALL) {
        assert!(std::time::Instant::now() < end, "a fetch did not end");
        std::thread::sleep(std::time::Duration::from_millis(1));
        app.tick_live(now);
    }
}

#[test]
fn agy_model_label_becomes_an_id_once_the_models_are_known() -> anyhow::Result<()> {
    let mut fx = fx();
    let fake = live_fixture(&mut fx);
    fx.app.ctx.cfg.frag.agents.push("agy".into());
    fx.app.ctx.cfg.agents.agy.default_model = "Agy Model (High)".into();
    let mut form = super::crew_new::CrewNew::new(&fx.app.ctx, "/work")?;
    let role = crate::crew::model::Role::Executor;
    form.roles.insert(role, Some(super::crew_new::agent_defaults(&fx.app.ctx, AgentKind::Agy)));
    assert_eq!(form.roles[&role].as_ref().unwrap().model, "Agy Model (High)");
    fx.app.dialog = Some(Dialog::CrewNew(Box::new(form)));
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while fx.app.ctx.cfg.agents.agy.default_model != "agy-model" {
        assert!(std::time::Instant::now() < end, "the label was not resolved");
        fx.app.tick_live(crate::model::now_ms());
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let Some(Dialog::CrewNew(form)) = &fx.app.dialog else { panic!("expected the dialog") };
    let spec = form.roles[&role].as_ref().unwrap();
    assert_eq!((spec.model.as_str(), spec.effort.as_str()), ("agy-model", "high"));
    assert_eq!(fx.app.ctx.cfg.agents.agy.default_effort, "high");
    // In the list a known id asks for nothing, an unknown label asks once.
    let models = || fake.calls.lock().unwrap().iter().filter(|call| **call == ("models", AgentKind::Agy)).count();
    fx.app.dialog = None;
    fx.app.tick_live(crate::model::now_ms());
    assert_eq!(models(), 1);
    Ok(())
}

#[test]
fn live_quota_changes_in_an_open_console_and_dialogs() -> anyhow::Result<()> {
    let mut fx = fx();
    crew_fixture(&mut fx, "Live fixture")?;
    fx.app.reload();
    let quotas = live_fixture(&mut fx);
    let files = |fx: &Fx| -> Vec<_> { std::fs::read_dir(&fx.app.ctx.paths.data_dir).unwrap().flatten().map(|e| e.file_name()).collect() };
    let before = files(&fx);
    let t0 = crate::model::now_ms();
    // The list shows no quota: nothing is asked.
    settle_live(&mut fx.app, t0);
    assert!(quotas.calls.lock().unwrap().is_empty());
    quotas.set(AgentKind::Claude, Ok(0.33));
    fx.app.on_key(code(KeyCode::Enter));
    {
        let _running = quotas.gate.lock().unwrap();
        fx.app.tick_live(t0);
        let out = render(&mut fx.app, 160, 40);
        assert!(out.contains("CL …"), "{out}");
    }
    settle_live(&mut fx.app, t0);
    let bar = if super::theme::colored() { "████████" } else { "███░░░░░" };
    assert!(render(&mut fx.app, 160, 40).contains(&format!("5h {bar}  33%")));
    assert!(!render(&mut fx.app, 160, 40).contains('…'), "every quota of the crew loads");
    quotas.set(AgentKind::Claude, Ok(0.57));
    settle_live(&mut fx.app, t0 + 240_000);
    let out = render(&mut fx.app, 160, 40);
    assert!(out.contains(" 33%") && out.contains(" 4m "), "asked at most every 5 minutes, with the age: {out}");
    settle_live(&mut fx.app, t0 + 300_000);
    assert!(render(&mut fx.app, 160, 40).contains(" 57%"), "the open console follows");
    quotas.set(AgentKind::Claude, Err("rate limited (429)"));
    settle_live(&mut fx.app, t0 + 10 * 60_000);
    assert!(render(&mut fx.app, 160, 40).contains(" 57%"), "a failure keeps the last live value");
    for agent in AgentKind::ALL { quotas.set(agent, Err("rate limited (429)")); }
    for minute in [15, 20, 25, 30, 35, 40] { settle_live(&mut fx.app, t0 + minute * 60_000); }
    let all = render(&mut fx.app, 160, 40);
    assert_eq!(all.matches(" unavailable").count(), fx.app.ctx.cfg.enabled_agents().len(), "every quota fits the pane: {all}");
    let out = render(&mut fx.app, 160, 40);
    assert!(out.contains("CL unavailable") && !out.contains("57%") && !out.contains("cached"), "{out}");
    // The Usage dialog says why.
    fx.app.on_key(code(KeyCode::Esc));
    fx.app.on_key(ch('u'));
    settle_live(&mut fx.app, t0 + 41 * 60_000);
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("unavailable: rate limited (429)"), "{out}");
    for agent in AgentKind::ALL { quotas.set(agent, Ok(0.05)); }
    // `r` ends a back-off, but nobody is asked twice in 5 minutes.
    let asked = || quotas.calls.lock().unwrap().iter().filter(|(kind, _)| *kind == "quota").count();
    settle_live(&mut fx.app, t0 + 46 * 60_000);
    fx.app.on_key(ch('r'));
    settle_live(&mut fx.app, t0 + 46 * 60_000);
    let before_r = asked();
    settle_live(&mut fx.app, t0 + 47 * 60_000);
    fx.app.on_key(ch('r'));
    settle_live(&mut fx.app, t0 + 47 * 60_000);
    assert_eq!(asked(), before_r);
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("  5%") && !out.contains("429"), "{out}");
    assert_eq!(files(&fx), before, "no file is written");
    Ok(())
}

#[test]
fn usage_shows_the_age_of_every_window() {
    let mut fx = fx();
    let quotas = live_fixture(&mut fx);
    let now = crate::model::now_ms();
    *quotas.resets_at_ms.lock().unwrap() = [Some(now + 135 * 60_000), Some(now + 3 * 86_400_000)];
    quotas.set(AgentKind::Claude, Ok(0.91));
    fx.app.on_key(ch('u'));
    settle_live(&mut fx.app, now);
    fx.app.tick_live(now + 4 * 60_000);
    for (w, h) in [(160, 40), (120, 30), (60, 16), (50, 30), (160, 8)] {
        let buffer = render_buffer(&mut fx.app, w, h);
        let out = buffer_text(&buffer);
        assert!(out.matches(" · 4m").count() >= 2, "{w}x{h}\n{out}");
        assert!(styled_text(&buffer, " 91%", super::theme::err()), "{w}x{h}\n{out}");
    }
}

#[test]
fn crew_console_shows_subagent_runs_quota_diff_stat_and_role_keys() -> anyhow::Result<()> {
    use crate::crew::{db::{self, EventInput}, model::Role};
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Look fixture")?;
    let quotas = live_fixture(&mut fx);
    quotas.set(AgentKind::Claude, Ok(0.42));
    let add = |kind, role, parent, text, payload| db::event(&fx.app.ctx.store.conn, &sid,
        EventInput { kind, role, task: None, parent, text, payload });
    let done = add("subagent_start", Some(Role::Executor), None, "find the search SQL", json!({"name":"Explore"}))?;
    add("tool_start", Some(Role::Executor), Some(done), "grep one", json!({"name":"Grep"}))?;
    add("tool_start", Some(Role::Executor), Some(done), "read two", json!({"name":"Read"}))?;
    add("tool_result", Some(Role::Executor), Some(done), "found it", json!({"id":"s1","tokens":31_000}))?;
    add("subagent_start", Some(Role::Executor), None, "", json!({"name":"Scout"}))?;
    let conn = &fx.app.ctx.store.conn;
    conn.execute("UPDATE crew_roles SET status='running' WHERE session_id=?1 AND role='executor'", [&sid])?;
    conn.execute("INSERT INTO crew_tasks(session_id,ord,title,details_md,verify_md,status,tries,diff_stat)
        VALUES (?1,1,'Edit','','','accepted',1,?2)", rusqlite::params![sid,
        json!({"files":["/a","/b"],"stat":" a | 3 ++-\n b | 1 +\n 2 files changed, 3 insertions(+), 1 deletion(-)\n"}).to_string()])?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    settle_live(&mut fx.app, crate::model::now_ms());
    let folded = render(&mut fx.app, 160, 40);
    assert!(folded.contains("▸ 4 steps · 2 tools, 1 search, 1 read · running Scout…"), "{folded}");
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(code(KeyCode::Up));
    fx.app.on_key(code(KeyCode::Enter));
    let out = render(&mut fx.app, 160, 40);
    assert!(out.contains("▸ Explore  subagent find the search SQL") && out.contains("2 tools · 31k tok"), "{out}");
    assert!(out.contains("▸ Scout") && out.contains("  42%") && out.contains("+3 −1"), "{out}");
    fx.app.on_key(ch('4'));
    assert!(render(&mut fx.app, 160, 40).contains("▸ Scout"));
    // From the Chat tab: `r` selects the Executor in the sidebar, `m` edits its model.
    fx.app.on_key(ch('1'));
    fx.app.on_key(ch('r'));
    fx.app.on_key(ch('r'));
    fx.app.on_key(ch('m'));
    let buffer = render_buffer(&mut fx.app, 160, 40);
    let out = buffer_text(&buffer);
    assert!(out.contains("Model for Executor · Codex"), "{out}");
    assert!(styled_text(&buffer, "Model for Executor · Codex", super::theme::accent()), "{out}");
    fx.app.on_key(code(KeyCode::Esc));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] { render(&mut fx.app, w, h); }
    // A new turn of the Executor: the unmatched Scout of the earlier (crashed) turn is not running.
    db::event(&fx.app.ctx.store.conn, &sid, EventInput { kind: "turn", role: Some(Role::Executor), task: None, parent: None,
        text: "Next assignment", payload: json!(null) })?;
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    console.refresh(&fx.app.ctx)?;
    let out = render(&mut fx.app, 160, 40);
    assert_eq!(out.lines().filter(|line| line.contains("Scout") && line.contains("0 tools")).count(), 1, "{out}");
    assert!(!out.contains("▸ Scout"), "{out}"); // The empty historical run has no expandable detail.
    // A long folder path keeps one line of the Crew pane: the quota stays visible at 120x30.
    let long = format!("/tmp/{}", "deeply-nested-folder/".repeat(8));
    fx.app.ctx.store.conn.execute("UPDATE sessions SET cwd=?2 WHERE id=?1", rusqlite::params![sid, long])?;
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    console.refresh(&fx.app.ctx)?;
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("  42%") && out.contains("…"), "{out}");
    Ok(())
}

#[test]
fn crew_console_sidebar_keeps_effort_hangs_task_lines_and_names_changes() -> anyhow::Result<()> {
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Sidebar fixture")?;
    let conn = &fx.app.ctx.store.conn;
    conn.execute("UPDATE crew_roles SET model='gemini-4-hydrogen-preview',effort='high' WHERE session_id=?1 AND role='reviewer'", [&sid])?;
    conn.execute("UPDATE crews SET roles_json=json_set(roles_json,'$.reviewer.model','gemini-4-hydrogen-preview-with-an-even-longer-name','$.reviewer.effort','high') WHERE session_id=?1", [&sid])?;
    conn.execute("INSERT INTO crew_tasks(session_id,ord,title,details_md,verify_md,status,tries,diff_stat)
        VALUES (?1,1,'Update the sample file and document the expected output for the verification step','','','accepted',1,?2)", rusqlite::params![sid,
        json!({"files":["/a"],"stat":" a | 1 +\n 1 file changed, 1 insertion(+)\n"}).to_string()])?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let out = render(&mut fx.app, 120, 30);
    // A long model name gives way: the effort stays visible at the pane edge.
    let reviewer_profile = out.lines().skip_while(|line| !line.contains("Reviewer")).nth(1).unwrap_or_default();
    assert!(reviewer_profile.contains("… · high"), "{out}");
    // A wrapped task line hangs under its title, not at the pane edge.
    let wrapped = out.lines().skip_while(|line| !line.contains("✓ 1  Update the sample")).nth(1).unwrap_or_default();
    assert!(wrapped.starts_with("  │      "), "{wrapped}\n{out}");
    assert!(out.contains("Changes   off") && out.contains("Tracked   nothing is tracked"), "{out}");
    // The Plan panel names its scroll keys.
    crate::crew::db::event(&fx.app.ctx.store.conn, &sid, crate::crew::db::EventInput { kind: "plan", role: None, task: None,
        parent: None, text: "Planner submitted a plan", payload: json!({}) })?;
    fx.app.on_key(code(KeyCode::Esc));
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(ch('2'));
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("↑↓ Scroll") && out.contains("1-4 Tabs") && out.contains("tab Input") && out.contains("esc Back") && out.contains("? Keys"), "{out}");
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] { render(&mut fx.app, w, h); }
    Ok(())
}

#[test]
fn crew_diff_counts_files_in_the_singular() {
    assert_eq!(super::crew_diff::files_text(1), "1 file");
    assert_eq!(super::crew_diff::files_text(2), "2 files");
}

#[test]
fn crew_card_text_wraps_on_words() {
    let card = super::crew_card::Card::approvals("ask");
    for width in [40u16, 50, 60] {
        let lines = card.lines(width, 10, 0, 1).0.iter().map(ToString::to_string).collect::<Vec<_>>();
        for word in ["Bypass", "approvals.", "confirm."] {
            assert!(lines.iter().any(|line| line.split(' ').any(|part| part == word)), "{word} at {width}: {lines:?}");
        }
    }
}

#[test]
fn crew_roles_tab_toggles_shared_subagents_of_a_role() -> anyhow::Result<()> {
    use super::console::Action;
    use crate::crew::{engine::Command, model::Role};
    let mut fx = fx();
    crew_fixture(&mut fx, "Subagent fixture")?;
    let agents = fx.app.ctx.paths.config_dir.join("agents");
    std::fs::create_dir_all(&agents)?;
    for name in ["lint", "rev"] { std::fs::write(agents.join(format!("{name}.md")), format!("---\ndescription: {name}\n---\n"))?; }
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    console.key(&fx.app.ctx, code(KeyCode::Tab))?;
    console.key(&fx.app.ctx, ch('4'))?;
    let error = console.key(&fx.app.ctx, ch('s')).err().unwrap().to_string();
    assert!(error.contains("uses no subagents"), "{error}");
    console.key(&fx.app.ctx, code(KeyCode::Down))?;
    console.key(&fx.app.ctx, code(KeyCode::Down))?;
    assert!(console.key(&fx.app.ctx, ch('s'))?.is_none());
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("[x] lint") || h < 8, "{w}x{h}\n{out}");
    }
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    let Some(Action::Command(Command::SetRole(Role::Executor, Some(spec)))) = console.key(&fx.app.ctx, ch(' '))? else { panic!("toggle") };
    assert_eq!(spec.subagents, ["rev"]);
    console.key(&fx.app.ctx, code(KeyCode::Down))?;
    let Some(Action::Command(Command::SetRole(_, Some(spec)))) = console.key(&fx.app.ctx, ch(' '))? else { panic!("toggle") };
    assert_eq!(spec.subagents, ["lint"]);
    // esc closes the picker, then the keys act on roles again.
    assert!(console.cancel());
    assert!(console.key(&fx.app.ctx, ch('s')).is_ok());
    Ok(())
}

fn open_roles_tab(app: &mut App) {
    app.on_key(ch(','));
    while !matches!(&app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Roles) {
        app.on_key(code(KeyCode::Right));
    }
}

fn select_settings_entry(app: &mut App, name: &str) {
    let Some(Dialog::Settings(st)) = &mut app.dialog else { panic!("expected settings dialog") };
    st.sel = st.entries.iter().position(|e| e.name == name).unwrap_or_else(|| panic!("no entry {name}"));
}

#[test]
fn settings_roles_tab_edits_defaults_and_manages_presets() {
    use crate::crew::model::Role;
    let mut f = fx();
    let config = f.app.ctx.paths.config_dir.join("config.toml");
    std::fs::create_dir_all(&f.app.ctx.paths.config_dir).unwrap();
    std::fs::write(&config, "# keep me\n").unwrap();
    crate::config::save_crew_preset(&f.app.ctx.paths, "mine", &f.app.ctx.cfg.crew.preset("default").unwrap()).unwrap();
    f.app.reload_config().unwrap();
    open_roles_tab(&mut f.app);
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("Roles") && out.contains("Coordinator"), "{w}x{h}\n{out}");
    }
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Planner prompt") && out.contains("mine"), "{out}");

    // Default spec: agent, model and effort come from the live lists.
    crew_catalog_fixture(&mut f);
    // Saved in the file: every change reads it again.
    std::fs::write(&config, std::fs::read_to_string(&config).unwrap().replace("# keep me\n", "# keep me\n[frag]\nagents = [\"claude\", \"codex\", \"agy\"]\n")).unwrap();
    settle_catalogs(&mut f.app);
    select_settings_entry(&mut f.app, "Planner default");
    assert!(render(&mut f.app, 120, 30).contains("Claude · claude-opus-5-5 · high"));
    f.app.on_key(ch('a'));
    assert!(render(&mut f.app, 120, 30).contains("Agent for Planner"));
    f.app.on_key(code(KeyCode::Down));
    f.app.on_key(code(KeyCode::Enter));
    let saved = |f: &Fx| { let spec = &f.app.ctx.cfg.crew.roles[&Role::Planner]; (spec.agent, spec.model.clone(), spec.effort.clone()) };
    assert_eq!(saved(&f), (AgentKind::Codex, String::new(), "medium".into()));
    assert!(render(&mut f.app, 120, 30).contains("Codex · default (gpt-fixture) · medium · yours"));
    f.app.on_key(ch('e'));
    f.app.on_key(code(KeyCode::Up));
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(saved(&f), (AgentKind::Codex, String::new(), "low".into()));
    f.app.on_key(ch('m'));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("Model for Planner · Codex") && out.contains("▌ gpt-fixture"), "{w}x{h}\n{out}");
    }
    // A name that is not offered cannot be saved.
    type_str(&mut f.app, "gpt-typed");
    f.app.on_key(code(KeyCode::Enter));
    assert!(render(&mut f.app, 120, 30).contains("No matches"));
    f.app.on_key(code(KeyCode::Esc));
    assert!(matches!(f.app.dialog, Some(Dialog::Settings(_))) && saved(&f).1.is_empty());
    f.app.on_key(ch('m'));
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(saved(&f), (AgentKind::Codex, "gpt-fixture".into(), "low".into()));
    let raw = std::fs::read_to_string(&config).unwrap();
    assert!(raw.contains("# keep me") && raw.contains("[crew.roles.planner]"), "{raw}");
    let backups = || std::fs::read_dir(&f.app.ctx.paths.config_dir).unwrap().flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("config.toml.bak.")).count();
    assert!(backups() >= 3);
    f.app.on_key(ch('x'));
    assert!(!f.app.ctx.cfg.crew.roles.contains_key(&Role::Planner));

    // Presets: rename, then delete after a confirmation.
    select_settings_entry(&mut f.app, "mine");
    f.app.on_key(ch('r'));
    for _ in 0..4 { f.app.on_key(code(KeyCode::Backspace)); }
    type_str(&mut f.app, "better");
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.ctx.cfg.crew.presets.contains_key("better") && !f.app.ctx.cfg.crew.presets.contains_key("mine"));
    select_settings_entry(&mut f.app, "better");
    f.app.on_key(ch('x'));
    assert!(f.app.ctx.cfg.crew.presets.contains_key("better"), "one x only asks");
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("x again deletes") || h < 16, "{w}x{h}");
        assert!(out.contains("esc Close"), "{w}x{h}\n{out}");
    }
    f.app.on_key(ch('x'));
    assert!(!f.app.ctx.cfg.crew.presets.contains_key("better"));
    assert!(std::fs::read_to_string(&config).unwrap().contains("# keep me"));
}

#[test]
fn settings_roles_picker_retries_unavailable_catalog_without_saving_typed_values() {
    let mut f = fx();
    let fake = crew_catalog_fixture(&mut f);
    *fake.models.lock().unwrap() = Some("catalog offline".into());
    open_roles_tab(&mut f.app);
    select_settings_entry(&mut f.app, "Planner default");
    settle_catalogs(&mut f.app);
    f.app.on_key(ch('m'));
    let out = render(&mut f.app, 50, 30);
    assert!(out.contains("catalog offline") && out.contains("Retry"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.ctx.cfg.crew.roles.is_empty());
    *fake.models.lock().unwrap() = None;
    f.app.on_key(ch('r'));
    wait_until("settings catalog retry", || {
        f.app.tick_live(crate::model::now_ms());
        matches!(f.app.live.models(AgentKind::Claude), crate::live::State::Ready(..))
    });
    let out = render(&mut f.app, 50, 30);
    assert!(out.contains("▌ claude-opus-5-5"), "{out}");
}

#[test]
fn settings_roles_tab_prompt_opens_the_editor_on_an_additions_template() {
    let mut f = fx();
    open_roles_tab(&mut f.app);
    select_settings_entry(&mut f.app, "Reviewer prompt");
    f.app.on_key(code(KeyCode::Enter));
    let path = f.app.ctx.paths.config_dir.join("roles/reviewer.md");
    assert!(matches!(&f.app.pending, Some(super::app::Pending::Edit { path: p, tab: crate::settings::Tab::Roles, .. }) if *p == path));
    crate::settings::ensure_file(&f.app.ctx.paths, &path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("<!--\nThis file holds additions appended after the built-in prompt."));
    assert!(text.contains("Complete HTML comments are stripped everywhere, including Markdown code."));
    assert!(text.contains("Unclosed comment openers are kept as text."));
    let role = crate::crew::model::Role::Reviewer;
    assert!(text.contains(&format!("> {}\n-->\n", crate::crew::prompts::default_prompt(role))));
    assert_eq!(crate::crew::prompts::additions(&f.app.ctx.paths.config_dir, role).unwrap(), None);
    std::fs::write(&path, "Keep my additions").unwrap();
    crate::settings::ensure_file(&f.app.ctx.paths, &path).unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), "Keep my additions");
}

fn team_workspace(f: &mut Fx) {
    f.app.ctx.cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
        name: "frag-team".into(), url: "https://hub.example.com".into(), role: "rw".into(), ..Default::default()
    });
}

#[test]
fn crew_of_a_team_workspace_opens_read_only_without_input_cards_undo_or_role_changes() -> anyhow::Result<()> {
    use super::console::Console;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Team crew")?;
    crew_wait(&fx, &sid, json!({"User":{"id":0,"continuation":{"role":"coordinator","task":null,"text":"Go","followup":false}}}),
        ("ask_user", "Confirm scope?", json!({"options":null})))?;
    crate::crew::db::event(&fx.app.ctx.store.conn, &sid, crate::crew::db::EventInput {
        kind: "message", role: None, task: None, parent: None, text: "Memory pass ended early", payload: json!(null),
    })?;
    let roles = fx.app.ctx.paths.config_dir.join("roles");
    std::fs::create_dir_all(&roles)?;
    std::fs::write(roles.join("coordinator.md"), "Reader's local addition.")?;
    fx.app.ctx.store.set_session_workspace(&sid, "frag-team", "ro")?;
    team_workspace(&mut fx);
    fx.app.reload();
    fx.app.on_key(ch('w'));
    assert_eq!(fx.app.workspace, "frag-team");
    let row = fx.app.list_rows.iter().position(|row| matches!(row, super::app::ListRow::Local { session, .. } if session.id == sid)).expect("crew row in the team list");
    fx.app.sel = row;
    fx.app.on_key(code(KeyCode::Enter));
    assert!(matches!(fx.app.screen, Screen::Console(_)));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("Team crew") && out.contains("Chat") && out.contains("Read-only"), "{w}x{h}\n{out}");
        assert!(!out.contains("Message ›") && !out.contains("Answer ›"), "{w}x{h}\n{out}");
        if h >= 16 { assert!(out.contains("Memory pass ended early"), "{w}x{h}\n{out}"); }
    }
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    for text in ["hello", "/pause", "/model fast"] {
        for c in text.chars() { assert!(console.key(&fx.app.ctx, ch(c))?.is_none()); }
        assert!(console.key(&fx.app.ctx, code(KeyCode::Enter))?.is_none());
    }
    assert!(console.draft().is_empty());
    console.key(&fx.app.ctx, code(KeyCode::Tab))?;
    for key in ['p', 'u', 'y'] { assert!(console.key(&fx.app.ctx, ch(key))?.is_none(), "{key}"); }
    console.key(&fx.app.ctx, ch('3'))?;
    for key in ['u', 'k', 'm', 'd'] { assert!(console.key(&fx.app.ctx, ch(key))?.is_none(), "{key}"); }
    console.key(&fx.app.ctx, ch('4'))?;
    for key in ['a', 'm', 'e', 'o', 's', 'p'] { assert!(console.key(&fx.app.ctx, ch(key))?.is_none(), "{key}"); }
    assert!(console.key(&fx.app.ctx, KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL))?.is_none());
    // The Chat still scrolls and filters.
    console.key(&fx.app.ctx, ch('1'))?;
    console.key(&fx.app.ctx, ch('f'))?;
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("Coordinator · f Filter"), "{out}");
    fx.app.on_key(ch('4'));
    let out = render(&mut fx.app, 120, 30);
    // The reader's own prompt additions do not belong to the team's crew.
    assert!(out.contains("4 Roles") && out.lines().any(|line| line.contains("│ Prompt        —")), "{out}");
    assert!(!out.contains("coordinator.md") && !out.contains("built-in") && !out.contains("p Edit"), "{out}");
    // A crew that is not in a team workspace keeps its input.
    fx.app.ctx.store.set_session_workspace(&sid, "personal", "private")?;
    let own = Console::open(&fx.app.ctx, sid, false)?;
    fx.app.screen = Screen::Console(Box::new(own));
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("─ Answer ") && out.contains("› Type an answer"), "{out}");
    Ok(())
}

#[test]
fn crew_row_without_crew_data_in_a_team_workspace_opens_a_read_only_detail() -> anyhow::Result<()> {
    let mut fx = fx();
    team_workspace(&mut fx);
    let sid = fx.app.ctx.store.create_session_in("Shared crew", "/w", "frag", "frag-team", "ro")?;
    fx.app.ctx.store.conn.execute("UPDATE sessions SET kind='crew' WHERE id=?1", [&sid])?;
    fx.app.reload();
    fx.app.on_key(ch('w'));
    let row = fx.app.list_rows.iter().position(|row| matches!(row, super::app::ListRow::Local { session, .. } if session.id == sid)).expect("row");
    fx.app.sel = row;
    fx.app.on_key(code(KeyCode::Enter));
    assert!(fx.app.pending.is_none(), "no native launch");
    assert!(matches!(fx.app.screen, Screen::Detail(_)), "opens the read-only detail");
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("team workspace crew") && out.contains("read-only"), "{out}");
    Ok(())
}

#[test]
fn crew_share_dialog_fixes_read_only_and_toggles_diffs() -> anyhow::Result<()> {
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Crew share")?;
    team_workspace(&mut fx);
    fx.app.reload();
    fx.app.sel = fx.app.sessions.iter().position(|s| s.id == sid).unwrap();
    fx.app.on_key(ch('p'));
    assert!(matches!(fx.app.dialog, Some(Dialog::ShareSession(_))));
    assert!(render(&mut fx.app, 120, 30).contains("Crew snapshot (ro)"));
    fx.app.on_key(code(KeyCode::Down));
    fx.app.on_key(code(KeyCode::Right));
    assert!(render(&mut fx.app, 120, 30).contains("Crew snapshot (ro)"));
    fx.app.on_key(code(KeyCode::Down));
    fx.app.on_key(code(KeyCode::Down));
    fx.app.on_key(ch(' '));
    let Some(Dialog::ShareSession(form)) = &fx.app.dialog else { unreachable!() };
    assert!(matches!(&form.kind,
        ShareSessionMode::Share { share_mode, crew_diffs: Some(true), scan, .. } if share_mode == "ro" && scan.clean));
    Ok(())
}

#[test]
fn crew_share_dialog_shows_a_build_error_and_blocks_sharing() -> anyhow::Result<()> {
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Broken crew")?;
    fx.app.ctx.store.conn.execute("UPDATE crews SET tracked_json='not json' WHERE session_id=?1", [&sid])?;
    team_workspace(&mut fx);
    fx.app.reload();
    fx.app.sel = fx.app.sessions.iter().position(|s| s.id == sid).unwrap();
    fx.app.on_key(ch('p'));
    let Some(Dialog::ShareSession(form)) = &fx.app.dialog else { panic!("share dialog") };
    let ShareSessionMode::Share { scan, .. } = &form.kind else { unreachable!() };
    assert!(scan.error.is_some() && scan.findings_summary.is_none() && !scan.clean, "{scan:?}");
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("Cannot share") && !out.contains("Redact secrets") && !out.contains("BLOCKED"), "{out}");
    // Redact does not unblock it: Enter keeps the dialog with the error.
    fx.app.on_key(ch('x'));
    fx.app.on_key(code(KeyCode::Enter));
    let Some(Dialog::ShareSession(form)) = &fx.app.dialog else { panic!("dialog stays open") };
    assert!(form.error.as_deref().is_some_and(|e| e.starts_with("cannot share")), "{:?}", form.error);
    Ok(())
}

#[test]
fn remote_preview_and_search_classify_crew_role_and_tool_turns() {
    use crate::workspace::{RemoteSessionTurn, TurnTimestamp};
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "http://127.0.0.1:9", "rw");
    let turn = |role: &str, text: &str| RemoteSessionTurn { role: role.into(), text: text.into(), ts: None };
    seed_remote_session_cache(&f.app.ctx.store, "frag-team", "snap-crew", "Remote crew", "ro", "alice", None, None, vec![
        turn("user", "Ship the parser"),
        turn("executor", "executor_reply_phrase landed"),
        turn("tool:executor", "Bash: cargo test tool_only_phrase"),
        // An out-of-range epoch must not overflow when converted to milliseconds.
        RemoteSessionTurn { role: "reviewer".into(), text: "Looks fine".into(), ts: Some(TurnTimestamp::Epoch(i64::MIN)) },
    ]);
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");
    let search = |f: &mut Fx, query: &str| -> Vec<SearchHit> {
        f.app.on_key(ch('/'));
        for c in query.chars() { f.app.on_key(ch(c)); }
        let hits = f.app.search.as_ref().map(|s| s.hits.clone()).unwrap_or_default();
        f.app.on_key(code(KeyCode::Esc));
        hits
    };
    let hits = search(&mut f, "executor_reply_phrase");
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].kind, ItemKind::Assistant);
    assert!(search(&mut f, "tool_only_phrase").is_empty(), "tool rows stay out of search");

    let row = f.app.ctx.store.get_shared_session_cache("snap-crew").unwrap().unwrap();
    f.app.open_remote_detail(&row, None, String::new());
    let Screen::Detail(d) = &f.app.screen else { panic!("detail") };
    assert_eq!(d.items.iter().map(|item| item.kind).collect::<Vec<_>>(),
        [ItemKind::User, ItemKind::Assistant, ItemKind::Tool, ItemKind::Assistant]);
    let hidden = render(&mut f.app, 120, 30);
    assert!(hidden.contains("executor_reply_phrase") && !hidden.contains("tool_only_phrase"), "{hidden}");
    f.app.on_key(ch('o'));
    assert!(render(&mut f.app, 120, 30).contains("tool_only_phrase"));
}

#[test]
fn crew_rate_limit_card_offers_wait_another_model_and_another_agent() -> anyhow::Result<()> {
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Rate card fixture")?;
    let reset = crate::model::now_ms() + 3 * 3_600_000;
    fx.app.ctx.store.conn.execute("UPDATE crews SET status='paused',runtime_json=json_set(runtime_json,'$.status','paused',
        '$.limit_pause',json('true'),'$.limits',json(?2)) WHERE session_id=?1",
        rusqlite::params![sid, serde_json::json!({"executor": reset}).to_string()])?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let time = crate::crew::engine::clock_text(reset);
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("Executor paused · rate limit"), "{w}x{h}\n{out}");
        // A reset after midnight names the day (`Sun 00:01`) and may wrap.
        let words = out.replace('│', " ").split_whitespace().collect::<Vec<_>>().join(" ");
        if h > 8 { assert!(words.contains(&format!("resets at {time}")) && out.contains("1 Wait"), "{w}x{h}\n{out}"); }
    }
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    assert!(console.key(&fx.app.ctx, ch('3'))?.is_none());
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("─ Agent for Executor ") && !out.contains("rate limit ─"), "{out}");
    fx.app.on_key(code(KeyCode::Esc));
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    assert!(console.key(&fx.app.ctx, ch('2'))?.is_none());
    assert!(render(&mut fx.app, 120, 30).contains("─ Model for Executor · Codex "));
    fx.app.on_key(code(KeyCode::Esc));
    // Wait hides the card; it stays hidden while the limit is the same.
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    assert!(console.key(&fx.app.ctx, ch('1'))?.is_none());
    console.refresh(&fx.app.ctx)?;
    let out = render(&mut fx.app, 120, 30);
    assert!(!out.contains("Executor paused · rate limit") && out.contains("rate limit"), "{out}");
    fx.app.shutdown();
    Ok(())
}

#[test]
fn crew_head_moved_card_adopts_switches_back_or_stops() -> anyhow::Result<()> {
    use super::console::Action;
    use crate::crew::engine::{Command, HeadChoice};
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Head card fixture")?;
    fx.app.ctx.store.conn.execute("UPDATE crews SET status='paused',runtime_json=json_set(runtime_json,'$.status','paused',
        '$.head_moved',json('true')) WHERE session_id=?1", [&sid])?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("Git HEAD moved outside frag") && out.contains("1 adopt"), "{w}x{h}\n{out}");
    }
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    assert!(matches!(console.key(&fx.app.ctx, ch('1'))?, Some(Action::Command(Command::Head(HeadChoice::Adopt, _)))));
    // Switch back and stop need the same digit twice; another key in between disarms.
    assert!(console.key(&fx.app.ctx, ch('3')).err().unwrap().to_string().contains("press 3 again to stop"));
    assert!(console.key(&fx.app.ctx, ch('2')).is_err());
    assert!(matches!(console.key(&fx.app.ctx, ch('2'))?, Some(Action::Command(Command::Head(HeadChoice::SwitchBack, _)))));
    assert!(console.key(&fx.app.ctx, ch('3')).is_err());
    assert!(matches!(console.key(&fx.app.ctx, ch('3'))?, Some(Action::Command(Command::Head(HeadChoice::Stop, _)))));
    // A reset or rebase on the crew branch: no adopt, 1 switches back.
    fx.app.ctx.store.conn.execute("UPDATE crews SET runtime_json=json_set(runtime_json,'$.head_rewritten',json('true'))
        WHERE session_id=?1", [&sid])?;
    // 2 armed "switch back"; the refreshed card maps 2 to stop, so the second press only arms stop.
    assert!(console.key(&fx.app.ctx, ch('2')).err().unwrap().to_string().contains("switch back"));
    console.refresh(&fx.app.ctx)?;
    assert!(console.key(&fx.app.ctx, ch('2')).err().unwrap().to_string().contains("press 2 again to stop"));
    fx.app.on_key(code(KeyCode::Esc));
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("1 switch back") && !out.contains("1 adopt"), "{w}x{h}\n{out}");
    }
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    assert!(console.key(&fx.app.ctx, ch('1')).is_err());
    assert!(matches!(console.key(&fx.app.ctx, ch('1'))?, Some(Action::Command(Command::Head(HeadChoice::SwitchBack, _)))));
    Ok(())
}

#[test]
fn crew_bare_approvals_opens_a_picker_and_fix_numbers_pick_tasks() -> anyhow::Result<()> {
    use super::console::Action;
    use crate::crew::{db, engine::Command, model::{Approvals, TaskInput}};
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Picker fixture")?;
    let tasks: Vec<TaskInput> = serde_json::from_value(serde_json::json!([{"title":"One","details_md":"a","verify_md":"b"},
        {"title":"Two","details_md":"a","verify_md":"b"}]))?;
    db::add_tasks(&fx.app.ctx.store.conn, &sid, &tasks)?;
    fx.app.ctx.store.conn.execute("UPDATE crew_tasks SET status='proposed' WHERE session_id=?1", [&sid])?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let send = |fx: &mut Fx, text: &str| -> anyhow::Result<Option<Action>> {
        let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
        console.key(&fx.app.ctx, KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))?;
        for c in text.chars() { console.key(&fx.app.ctx, ch(c))?; }
        console.key(&fx.app.ctx, code(KeyCode::Enter))
    };
    assert!(send(&mut fx, "/approvals")?.is_none());
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("/approvals · now") && out.contains("1 auto") && !out.contains("› /approvals"), "{w}x{h}\n{out}");
    }
    fx.app.on_key(ch('2'));
    assert!(render(&mut fx.app, 50, 8).contains("▌ 2 ask"));
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?, Some(Action::Command(Command::Approvals(Approvals::Ask, None)))));
    assert!(!render(&mut fx.app, 120, 30).contains("1 auto"));
    send(&mut fx, "/approvals")?;
    fx.app.on_key(ch('3'));
    assert!(render(&mut fx.app, 50, 8).contains("▌ 3 bypass"));
    fx.app.on_key(code(KeyCode::Enter));
    assert!(render(&mut fx.app, 120, 30).contains("Type bypass to confirm"));
    fx.app.on_key(code(KeyCode::Esc));
    send(&mut fx, "/approvals")?;
    fx.app.on_key(code(KeyCode::Esc));
    assert!(!render(&mut fx.app, 120, 30).contains("1 auto"));
    // The note rides inside RunTasks: the engine drops it when the picks fail.
    assert!(matches!(send(&mut fx, "/fix 2 1 keep it small")?, Some(Action::Command(Command::RunTasks(ids, Some(note))))
        if ids == [2, 1] && note == "keep it small"));
    assert!(matches!(send(&mut fx, "/fix 2")?, Some(Action::Command(Command::RunTasks(ids, None))) if ids == [2]));
    // A number that is not a proposed task makes the whole text a fix request.
    for text in ["2024 date regression", "7", "2 2024 date regression"] {
        assert!(matches!(send(&mut fx, &format!("/fix {text}"))?, Some(Action::Command(Command::Message(m))) if m == format!("Fix request: {text}")), "{text}");
    }
    assert!(matches!(send(&mut fx, "/fix the typo")?, Some(Action::Command(Command::Message(text))) if text == "Fix request: the typo"));
    Ok(())
}

#[test]
fn crew_new_dialog_uses_snapshots_on_a_dirty_git_tree_for_every_preset() -> anyhow::Result<()> {
    use crate::crew::model::Changes;
    let mut fx = fx();
    let folder = fx.dir.path().join("repo");
    std::fs::create_dir_all(&folder)?;
    let git = |args: &[&str]| std::process::Command::new("git").args(args).current_dir(&folder).output().map(|out| assert!(out.status.success()));
    git(&["init", "-q", "-b", "main"])?;
    git(&["-c", "user.name=F", "-c", "user.email=f@example.invalid", "commit", "-q", "--allow-empty", "-m", "Base"])?;
    std::fs::write(folder.join("dirty"), "user edit")?;
    fx.app.cwd = folder.display().to_string();
    fx.app.ctx.cfg.crew.changes = Changes::Git;
    fx.app.on_key(ch('n'));
    settle_folder(&mut fx.app);
    let form = crew_dialog(&mut fx.app);
    assert_eq!(form.changes, Changes::Snapshots);
    assert_eq!(form.preset, "default");
    fx.app.on_key(code(KeyCode::Down));
    fx.app.on_key(code(KeyCode::Down));
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let flat = render(&mut fx.app, w, h).replace('│', " ").split_whitespace().collect::<Vec<_>>().join(" ");
        for text in ["New session", "(•) snapshots", "uncommitted changes · git needs a clean tree", "git repo · main · dirty"] {
            assert!(flat.contains(text), "{w}x{h}: {text}: {flat}");
        }
    }
    let Some(Dialog::CrewNew(form)) = &mut fx.app.dialog else { panic!("expected crew dialog") };
    form.preset = "review-only".into();
    form.changes = Changes::Git;
    assert!(form.folder(&fx.app.ctx).is_err());
    fx.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&fx.app.dialog, Some(Dialog::CrewNew(form)) if form.error.as_deref()
        == Some("uncommitted changes · git needs a clean tree")));
    let at = locate(&mut fx.app, "no tracking");
    click(&mut fx.app, at);
    let Some(Dialog::CrewNew(form)) = &mut fx.app.dialog else { panic!() };
    assert_eq!(form.changes, Changes::Off);
    form.changes = Changes::Git;
    // The disabled Git choice leads to snapshots even with review-only selected.
    fx.app.on_key(code(KeyCode::Left));
    assert_eq!(crew_dialog(&mut fx.app).changes, Changes::Snapshots);
    Ok(())
}

#[test]
fn wrap_line_keeps_grapheme_clusters_whole() {
    // 👩‍💻 is three code points joined by ZWJ; it must never split across rows.
    let text = "ab👩‍💻cd👩‍💻".repeat(4);
    for w in 1..8 {
        let wrapped = ui::wrap_line(&ratatui::text::Line::raw(text.clone()), w);
        let joined: String = wrapped.iter().flat_map(|l| l.spans.iter().map(|s| s.content.to_string())).collect();
        assert_eq!(joined, text, "w={w}");
        for line in &wrapped {
            let row: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(!row.starts_with('\u{200d}') && !row.ends_with('\u{200d}'), "w={w} {row:?}");
            assert!(row.matches('\u{200d}').count() == row.matches("👩\u{200d}💻").count(), "w={w} {row:?}");
        }
    }
}

#[test]
fn crew_head_card_armed_stop_clears_when_the_card_goes() -> anyhow::Result<()> {
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Head arm fixture")?;
    let pause = |conn: &rusqlite::Connection| conn.execute("UPDATE crews SET status='paused',runtime_json=json_set(runtime_json,
        '$.status','paused','$.head_moved',json('true')) WHERE session_id=?1", [&sid]);
    pause(&fx.app.ctx.store.conn)?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    assert!(console.key(&fx.app.ctx, ch('3')).is_err());
    // The card goes away (resumed elsewhere), then the same HEAD pause comes back.
    fx.app.ctx.store.conn.execute("UPDATE crews SET status='running',runtime_json=json_set(runtime_json,'$.status','running',
        '$.head_moved',json('false')) WHERE session_id=?1", [&sid])?;
    console.refresh(&fx.app.ctx)?;
    pause(&fx.app.ctx.store.conn)?;
    console.refresh(&fx.app.ctx)?;
    assert!(console.key(&fx.app.ctx, ch('3')).err().unwrap().to_string().contains("press 3 again to stop"));
    Ok(())
}

#[test]
fn crew_head_card_new_pause_between_refreshes_starts_unarmed() -> anyhow::Result<()> {
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Head rearm fixture")?;
    let pause = |conn: &rusqlite::Connection| -> rusqlite::Result<()> {
        conn.execute("INSERT INTO crew_events(session_id,ts,kind,text,payload_json) VALUES(?1,1,'paused','head','null')", [&sid])?;
        conn.execute("UPDATE crews SET status='paused',runtime_json=json_set(runtime_json,
            '$.status','paused','$.head_moved',json('true')) WHERE session_id=?1", [&sid])?;
        Ok(())
    };
    pause(&fx.app.ctx.store.conn)?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    assert!(console.key(&fx.app.ctx, ch('3')).is_err());
    // Resumed and paused on HEAD again before the console refreshed: the old arm must not stop the crew.
    fx.app.ctx.store.conn.execute("INSERT INTO crew_events(session_id,ts,kind,text,payload_json) VALUES(?1,2,'resumed','','null')", [&sid])?;
    pause(&fx.app.ctx.store.conn)?;
    console.refresh(&fx.app.ctx)?;
    assert!(console.key(&fx.app.ctx, ch('3')).err().unwrap().to_string().contains("press 3 again to stop"));
    Ok(())
}

#[test]
fn crew_work_clock_runs_past_a_wait_answered_inside_the_crew() -> anyhow::Result<()> {
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Clock answered fixture")?;
    let conn = &fx.app.ctx.store.conn;
    conn.execute("UPDATE crews SET status='paused',runtime_json=json_set(runtime_json,'$.status','paused',
        '$.started_at',1000,'$.window_at',0) WHERE session_id=?1", [&sid])?;
    for (ts, kind) in [(11_000, "question"), (12_000, "answer"), (181_000, "paused"), (400_000, "cost")] {
        conn.execute("INSERT INTO crew_events(session_id,ts,kind,text,payload_json) VALUES(?1,?2,?3,'','{}')",
            rusqlite::params![sid, ts, kind])?;
    }
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let out = render(&mut fx.app, 160, 30);
    assert!(out.contains("3 min") && !out.contains("10 sec"), "{out}");
    let Screen::Console(console) = &fx.app.screen else { panic!("expected console") };
    assert_eq!(console.elapsed_seconds(), 180);
    Ok(())
}

#[test]
fn crew_work_clock_stops_at_the_wait_not_at_a_later_cost() -> anyhow::Result<()> {
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Clock fixture")?;
    let conn = &fx.app.ctx.store.conn;
    conn.execute("UPDATE crews SET status='waiting',runtime_json=json_set(runtime_json,'$.status','waiting',
        '$.started_at',1000,'$.window_at',0) WHERE session_id=?1", [&sid])?;
    for (ts, kind) in [(61_000, "permission"), (500_000, "cost")] {
        conn.execute("INSERT INTO crew_events(session_id,ts,kind,text,payload_json) VALUES(?1,?2,?3,'','{}')",
            rusqlite::params![sid, ts, kind])?;
    }
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let out = render(&mut fx.app, 160, 30);
    assert!(out.contains("1 min") && !out.contains("8 min"), "{out}");
    let Screen::Console(console) = &fx.app.screen else { panic!("expected console") };
    assert_eq!(console.elapsed_seconds(), 60);
    Ok(())
}

#[test]
fn crew_pane_long_root_keeps_the_quota_line() -> anyhow::Result<()> {
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Root fixture")?;
    let root = format!("/tmp/{}", "日本語/very-long-extra-root".repeat(6));
    fx.app.ctx.store.conn.execute("UPDATE crews SET changes_mode='snapshots',tracked_json=json_set(tracked_json,'$.roots',json_array(?2))
        WHERE session_id=?1", rusqlite::params![sid, root])?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let Screen::Console(console) = &mut fx.app.screen else { panic!("expected console") };
    console.quotas = vec![(crate::model::AgentKind::Claude, super::crew_quota::tests::ready(0.42, 0.1))];
    for (w, h) in [(160, 30), (120, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("5h") && out.contains("…"), "{w}x{h}\n{out}");
    }
    Ok(())
}

#[test]
fn crew_console_pills_keep_their_text_and_style_after_a_long_title() -> anyhow::Result<()> {
    use super::{console::Console, theme};
    use crate::crew::{db, model::TaskInput};
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, &"Long title 日本語 ".repeat(20))?;
    let conn = &fx.app.ctx.store.conn;
    db::add_tasks(conn, &sid, &(1..=3).map(|n| TaskInput {
        title: format!("Task {n}"), details_md: "Change the fixture".into(), verify_md: "Check the fixture".into(),
    }).collect::<Vec<_>>())?;
    let task = db::tasks(conn, &sid)?[1].id;
    conn.execute("UPDATE crew_roles SET tokens_in=1200000 WHERE session_id=?1 AND role='reviewer'", [&sid])?;
    let cases = [
        ("idle", None, "pending", false, false, "New", theme::accent()),
        ("running", Some("coordinator"), "pending", false, false, "Routing", theme::accent()),
        ("running", Some("planner"), "pending", false, false, "Planning", theme::accent()),
        ("running", Some("executor"), "running", false, false, "Executing 2/3", theme::accent()),
        ("running", Some("tester"), "testing", false, false, "Testing 2/3", theme::accent()),
        ("running", Some("reviewer"), "reviewing", false, false, "Reviewing 2/3", theme::accent()),
        ("running", Some("coordinator"), "accepted", false, false, "Wrapping up", theme::accent()),
        ("waiting", None, "pending", false, false, "! Needs you", theme::warn()),
        ("waiting", None, "pending", true, false, "! Approval", theme::warn()),
        ("paused", None, "pending", false, true, "Paused · Reviewer", theme::warn()),
        ("paused", None, "pending", false, false, "Paused", theme::warn()),
        ("done", None, "accepted", false, false, "✓ Done", theme::ok()),
        ("stopped", None, "pending", false, false, "Stopped", theme::dim()),
    ];
    for (status, role, task_status, permission, limited, label, style) in cases {
        let conn = &fx.app.ctx.store.conn;
        conn.execute("UPDATE crew_tasks SET status=?2 WHERE session_id=?1", (&sid, task_status))?;
        let active = role.map(|role| json!({"role":role,"task":task}));
        let waiting = permission.then(|| json!({"Permission":{"id":1}}));
        let limits = if limited { json!({"reviewer":null}) } else { json!({}) };
        conn.execute("UPDATE crews SET status=?2,runtime_json=json_set(runtime_json,'$.active',json(?3),
            '$.queue',json('[]'),'$.waiting',json(?4),'$.limit_pause',json(?5),'$.limits',json(?6),'$.tokens',220000)
            WHERE session_id=?1", rusqlite::params![sid, status, json!(active).to_string(),
                json!(waiting).to_string(), limited.to_string(), limits.to_string()])?;
        fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid.clone(), false)?));
        let buffer = render_buffer(&mut fx.app, 160, 40);
        let out = buffer_text(&buffer);
        let head = out.lines().next().unwrap();
        assert!(head.contains('…') && head.contains("220k tok · approvals auto") && head.trim_end().ends_with("esc Back"), "{head}");
        assert!(out.contains("1.2M tok"), "{out}");
        assert!(head.contains(label) && styled_text(&buffer, &format!(" {label} "), theme::filled(style)), "{label}\n{out}");
    }
    Ok(())
}

#[test]
fn crew_console_running_frame_at_five_sizes() -> anyhow::Result<()> {
    use super::{console::Console, theme};
    use crate::crew::{db::{self, EventInput}, model::{Role, TaskInput}};
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "frag crew ls a alias fcl")?;
    let conn = &fx.app.ctx.store.conn;
    db::add_tasks(conn, &sid, &["frag crew ls in cli.rs", "Tests for crew ls", "Alias fcl in ~/.config/zsh"]
        .map(|title| TaskInput { title: title.into(), details_md: "Update the fixture".into(), verify_md: "Check the fixture".into() }))?;
    let tasks = db::tasks(conn, &sid)?;
    let start = crate::model::now_ms() - 600_000;
    conn.execute("UPDATE crews SET status='running',approvals='ask',changes_mode='snapshots',
        runtime_json=json_set(runtime_json,'$.status','running','$.active',json(?2),'$.started_at',?3,
            '$.window_at',0,'$.tokens',220000),
        roles_json=json_set(roles_json,'$.coordinator.model','claude-haiku-5-5',
            '$.planner.model','claude-opus-5-5','$.tester.model','claude-sonnet-5-5'),
        tracked_json=json_set(tracked_json,'$.mode','snapshots','$.branch','feat/crew','$.tasks',json(?4))
        WHERE session_id=?1", rusqlite::params![sid, json!({"role":"reviewer","task":tasks[1].id}).to_string(), start,
            json!({tasks[0].id.to_string(): {"title":tasks[0].input.title,"before":"t1-before","after":"t1-after","edited":[],"accepted":true},
                   tasks[1].id.to_string(): {"title":tasks[1].input.title,"before":"t2-before","after":null,"edited":[],"accepted":false}}).to_string()])?;
    conn.execute("UPDATE crew_tasks SET status='accepted',diff_stat=?2 WHERE id=?1", (
        tasks[0].id, json!({"files":["src/cli.rs"],"stat":"1 file changed, 60 insertions(+), 3 deletions(-)"}).to_string()))?;
    conn.execute("UPDATE crew_tasks SET status='reviewing',tries=2,test_json='{\"result\":\"pass\"}',diff_stat=?2 WHERE id=?1",
        (tasks[1].id, json!({"files":["src/crew/tests.rs"],"stat":"1 file changed, 52 insertions(+), 2 deletions(-)"}).to_string()))?;
    conn.execute("UPDATE crew_roles SET tokens_in=CASE role WHEN 'coordinator' THEN 8000 WHEN 'planner' THEN 88000
        WHEN 'executor' THEN 97000 WHEN 'tester' THEN 17000 ELSE 10000 END WHERE session_id=?1", [&sid])?;
    conn.execute("UPDATE crew_roles SET status='running' WHERE session_id=?1 AND role='reviewer'", [&sid])?;
    conn.execute("UPDATE crew_events SET text='Add frag crew ls and a shell alias' WHERE session_id=?1 AND kind='user'", [&sid])?;
    db::event(conn, &sid, EventInput { kind: "plan", role: Some(Role::Planner), task: None, parent: None,
        text: "Planner submitted a plan", payload: json!({"first":1,"last":3}) })?;
    for (role, task, text) in [
        (Role::Coordinator, tasks[0].id, "Task 1 accepted. Task 2 goes to the Executor."),
        (Role::Executor, tasks[1].id, "The empty-store case now prints a message."),
        (Role::Tester, tasks[1].id, "Pass. Empty and filled stores print the right lines."),
    ] {
        db::event(conn, &sid, EventInput { kind: "message", role: Some(role), task: Some(task), parent: None,
            text, payload: json!({}) })?;
    }
    db::event(conn, &sid, EventInput { kind: "handoff", role: Some(Role::Executor), task: Some(tasks[1].id), parent: None,
        text: "crew_done", payload: json!({}) })?;
    db::event(conn, &sid, EventInput { kind: "turn", role: Some(Role::Reviewer), task: Some(tasks[1].id), parent: None,
        text: "Read the task diff", payload: json!({}) })?;
    db::event(conn, &sid, EventInput { kind: "tool_start", role: Some(Role::Reviewer), task: Some(tasks[1].id), parent: None,
        text: "src/crew/tests.rs", payload: json!({"name":"Read"}) })?;
    let mut console = Console::open(&fx.app.ctx, sid, false)?;
    console.quotas = {
        use super::crew_quota::tests::ready;
        let mut agy = ready(0.92, 0.3);
        let crate::live::State::Ready(windows, _) = &mut agy else { unreachable!() };
        windows.push(crate::live::Window { label: "3P 7d".into(), used: Ok(0.52), reset: "Tue".into(), age_ms: 0 });
        vec![(AgentKind::Claude, ready(0.33, 0.8)), (AgentKind::Codex, ready(0.66, 0.2)), (AgentKind::Agy, agy)]
    };
    fx.app.screen = Screen::Console(Box::new(console));

    for (w, h) in [(160, 40), (120, 30), (60, 16), (50, 30), (160, 8)] {
        let buffer = render_buffer(&mut fx.app, w, h);
        let out = buffer_text(&buffer);
        for text in ["◆ frag", "Reviewing 2/3", "Roles", "Tasks", "Chat", "Message", "›", "AG 5h 92%  7d 30%  3P 7d 52%"] {
            assert!(out.contains(text), "{text} at {w}x{h}\n{out}");
        }
        if w >= 100 && h >= 24 {
            for text in ["Crew", "1 of 3", "+60 −3", "+52 −2", "try 2", "97k tok", "Changes   snapshots · 3 taken",
                "CL 5h ", "  33%", "CX 5h ", "  66%", "AG 5h ", " now │", "used · resets · age", "a m e o change · 4 Roles", "all roles · f Filter", "↑ History"] {
                assert!(out.contains(text), "{text} at {w}x{h}\n{out}");
            }
            assert!(styled_text(&buffer, " 92%", theme::err()) && styled_text(&buffer, "  80%", theme::warn()), "{out}");
        } else {
            assert!(out.contains("✓1") && out.contains("◐2") && out.contains("○3"), "{w}x{h}\n{out}");
        }
        if w == 160 && h == 40 {
            assert!(out.contains("Read src/crew/tests.rs") && out.contains("task 2 ✓ passed") && out.contains("✓ plan v1"), "{out}");
            println!("{out}");
        }
    }
    for missing in [false, true] {
        if missing {
            let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
            let crate::live::State::Ready(windows, _) = &mut console.quotas[2].1 else { unreachable!() };
            for window in windows { window.used = Err("not reported".into()); }
        }
        for (w, h) in [(60, 12), (44, 10), (32, 9), (50, 8), (160, 8)] {
            let out = render(&mut fx.app, w, h);
            let slots = if missing { ["AG 5h unavailable", "7d unavailable", "3P 7d unavailable"] }
                else { ["AG 5h 92%", "7d 30%", "3P 7d 52%"] };
            let mut rest = out.as_str();
            for slot in slots {
                rest = rest.split_once(slot).unwrap_or_else(|| panic!("{slot} at {w}x{h}\n{out}")).1;
            }
            for label in ["Tasks", "1 Chat", "Message", "›"] {
                assert!(out.contains(label), "{label} at {w}x{h}\n{out}");
            }
            if w == 160 {
                assert!(out.lines().any(|line| line.contains("Tasks") && line.contains("3P 7d")), "{out}");
            }
        }
    }
    Ok(())
}

#[test]
fn crew_console_card_borders_and_tiny_input() -> anyhow::Result<()> {
    use super::{console::Console, theme};
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Card fixture")?;
    let reset = crate::model::now_ms() + 3_600_000;
    for (status, fields, heading, style) in [
        ("waiting", json!({"waiting":{"Question":{"id":1,"asking":{"role":"executor"},"text":"Which alias file?","options":["aliases.zsh",".zshrc"]}}}),
            "Executor asks · via Coordinator", theme::warn()),
        ("waiting", json!({"waiting":{"Permission":{"id":2,"path":"src/lib.rs"}}}), "Approval · Executor", theme::warn()),
        ("paused", json!({"limit_pause":true,"limits":{"reviewer":reset}}), "Reviewer paused · rate limit", theme::warn()),
        ("paused", json!({"head_moved":true}), "Git HEAD moved outside frag", theme::err()),
        ("idle", json!({}), "/approvals · now auto", theme::accent()),
    ] {
        fx.app.ctx.store.conn.execute("UPDATE crews SET status=?2,runtime_json=json_patch(
            json_remove(runtime_json,'$.waiting','$.limit_pause','$.limits','$.head_moved'),?3) WHERE session_id=?1",
            (&sid, status, fields.to_string()))?;
        let mut console = Console::open(&fx.app.ctx, sid.clone(), false)?;
        if status == "idle" {
            console.restore_draft("/approvals");
            assert!(console.key(&fx.app.ctx, code(KeyCode::Enter))?.is_none());
        }
        fx.app.screen = Screen::Console(Box::new(console));
        for (w, h) in [(160, 40), (120, 30), (60, 16), (50, 30), (160, 8)] {
            let buffer = render_buffer(&mut fx.app, w, h);
            let out = buffer_text(&buffer);
            assert!(styled_text(&buffer, heading, style.patch(theme::bold())), "{heading} at {w}x{h}\n{out}");
            assert!(out.contains(if heading.starts_with("Executor asks") { "Answer" } else { "Message" }), "{out}");
            assert!(out.contains('›'), "{out}");
        }
        if status == "idle" {
            use crate::crew::{engine::Command, model::Approvals};
            let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
            console.key(&fx.app.ctx, code(KeyCode::Down))?;
            let buffer = render_buffer(&mut fx.app, 160, 40);
            assert!(styled_text(&buffer, "ask    ", theme::selected()));
            let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
            assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
                Some(super::console::Action::Command(Command::Approvals(Approvals::Ask, None)))));
        }
    }
    Ok(())
}

fn crew_catalog_fixture(fx: &mut Fx) -> std::sync::Arc<crate::live::tests::Fake> {
    use crate::live::ModelInfo;
    let fake = live_fixture(fx);
    fx.app.ctx.cfg.frag.agents = AgentKind::ALL.map(|agent| agent.as_str().to_owned()).into();
    let model = |id: &str, resolved: &str, description: &str, default, efforts: &[&str], effort: &str| ModelInfo {
        id: id.into(), name: resolved.into(), resolved: resolved.into(), description: description.into(), default,
        efforts: efforts.iter().map(|effort| (*effort).into()).collect(), default_effort: Some(effort.into()),
    };
    fake.catalogs.lock().unwrap().extend([
        (AgentKind::Claude, vec![
            model("sonnet", "claude-sonnet-5-5", "a good reviewer, moderate quota", true, &["low", "medium"], "medium"),
            model("opus", "claude-opus-5-5", "strongest, uses more quota", false, &["high", "max"], "high"),
            model("haiku", "claude-haiku-5-5", "cheapest", false, &["low"], "low"),
        ]),
        (AgentKind::Codex, vec![model("gpt-fixture", "gpt-fixture", "", true, &["low", "medium"], "medium")]),
        (AgentKind::Agy, vec![model("gemini-fixture", "gemini-fixture", "", true, &["high"], "high")]),
    ]);
    for (agent, quota) in [(AgentKind::Claude, 0.31), (AgentKind::Codex, 0.64), (AgentKind::Agy, 0.12)] {
        fake.set(agent, Ok(quota));
    }
    fake
}

#[test]
fn crew_and_narrow_agent_pickers_show_the_exhausted_general_quota() -> anyhow::Result<()> {
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Weekly quota fixture")?;
    let fake = crew_catalog_fixture(&mut fx);
    fake.set(AgentKind::Agy, Ok(0.0));
    fake.weekly.lock().unwrap().insert(AgentKind::Agy, 1.0);
    fx.app.reload();
    fx.app.sel = fx.app.sessions.iter().position(|row| row.id == sid).unwrap();
    fx.app.on_key(code(KeyCode::Enter));
    settle_catalogs(&mut fx.app);

    let assert_blocker = |app: &mut App, width, height| {
        let buffer = render_buffer(app, width, height);
        let out = buffer_text(&buffer);
        assert!(out.lines().any(|line| line.rsplit_once("100%")
            .is_some_and(|(head, _)| head.trim_end_matches([' ', '█']).ends_with("7d"))), "{width}x{height}\n{out}");
        assert!(styled_text(&buffer, " 100%", super::theme::err()), "{width}x{height}\n{out}");
    };
    for (width, height) in [(160, 40), (120, 30)] {
        assert_blocker(&mut fx.app, width, height);
    }
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(ch('a'));
    for _ in 0..2 { fx.app.on_key(code(KeyCode::Down)); }
    for (width, height) in [(160, 40), (60, 16), (50, 30), (160, 8)] {
        assert_blocker(&mut fx.app, width, height);
    }
    fx.app.on_key(code(KeyCode::Esc));
    fx.app.on_key(code(KeyCode::Esc));
    fx.app.on_key(ch('n'));
    fx.app.on_key(code(KeyCode::Up));
    fx.app.on_key(code(KeyCode::Up));
    settle_catalogs(&mut fx.app);
    fx.app.on_key(ch('a'));
    for _ in 0..2 { fx.app.on_key(code(KeyCode::Down)); }
    for (width, height) in [(60, 16), (50, 30)] {
        assert_blocker(&mut fx.app, width, height);
    }
    Ok(())
}

fn offer_fixture_role_options(fake: &crate::live::tests::Fake) {
    let mut catalogs = fake.catalogs.lock().unwrap();
    for agent in [AgentKind::Claude, AgentKind::Codex] {
        let models = catalogs.get_mut(&agent).unwrap();
        models[0].efforts.push("high".into());
        let mut model = models[0].clone();
        model.id = "fixture-model".into();
        model.resolved = model.id.clone();
        model.name = model.id.clone();
        model.default = false;
        models.push(model);
    }
}

fn settle_catalogs(app: &mut App) {
    use crate::live::State;
    let now = crate::model::now_ms();
    settle_live(app, now);
    wait_until("live catalogs", || {
        app.tick_live(now);
        app.ctx.cfg.enabled_agents().iter().all(|agent| !matches!(app.live.models(*agent), State::Loading))
    });
}

fn crew_dialog(app: &mut App) -> &mut super::crew_new::CrewNew {
    let Some(Dialog::CrewNew(form)) = &mut app.dialog else { panic!("expected crew dialog") };
    form
}

/// Extract the whole pane from a 160x40 backend, including its borders and blank rows.
fn crew_pane(screen: &str, title: &str) -> String {
    let lines: Vec<_> = screen.lines().collect();
    let top = lines.iter().position(|line| line.contains(title)).unwrap();
    let start = lines[top].chars().position(|c| c == '╭').unwrap();
    let end = lines[top].chars().position(|c| c == '╮').unwrap();
    let mut pane = Vec::new();
    for line in &lines[top..] {
        let line: String = line.chars().skip(start).take(end - start + 1).collect();
        let bottom = line.starts_with('╰');
        pane.push(line);
        if bottom { break; }
    }
    pane.join("\n")
}

#[test]
fn crew_new_dialog_matches_the_160_by_40_design() -> anyhow::Result<()> {
    let mut fx = fx();
    crew_catalog_fixture(&mut fx);
    let folder = fx.dir.path().join("repo");
    std::fs::create_dir(&folder)?;
    for args in [&["init", "-q", "-b", "feat/crew"][..],
        &["config", "user.name", "F"], &["config", "user.email", "f@example.invalid"],
        &["commit", "-q", "--allow-empty", "-m", "Base"]] {
        assert!(std::process::Command::new("git").current_dir(&folder).args(args).status()?.success());
    }
    fx.app.cwd = "~/repo".into();
    fx.app.on_key(ch('n'));
    type_str(&mut fx.app, "frag crew ls a alias fcl");
    settle_folder(&mut fx.app);
    assert_eq!(crew_dialog(&mut fx.app).changes, crate::crew::model::Changes::Git);
    for _ in 0..2 { fx.app.on_key(code(KeyCode::Down)); }
    // The design shows snapshots chosen by hand in a clean repository.
    fx.app.on_key(code(KeyCode::Left));
    fx.app.on_key(code(KeyCode::Down));
    type_str(&mut fx.app, "~/.config/zsh");
    fx.app.on_key(code(KeyCode::Esc));
    for _ in 0..4 { fx.app.on_key(code(KeyCode::Down)); }
    settle_catalogs(&mut fx.app);
    settle_folder(&mut fx.app);
    let out = crew_pane(&render(&mut fx.app, 160, 40), "New session");
    assert_eq!(out, r#"╭─ New session ──────────────────────────────────────────────────────────────────────────────────────╮
│                                                                                                    │
│ Title       frag crew ls a alias fcl                                                               │
│ Folder      ~/repo  ✓ git repo · feat/crew · clean                                                 │
│                                                                                                    │
│ Changes     (•) snapshots  private snapshots of folder + extra paths; undo per task and file       │
│             ( ) git        branch frag/<slug> from HEAD, one commit per accepted task              │
│             ( ) off        no tracking; the Diff tab lists edited files                            │
│ Track also  ~/.config/zsh  outside the repo; files agents edit elsewhere are added too             │
│ Approvals   (•) auto   ( ) bypass   ( ) ask                            /approvals changes it later │
│ Questions   (•) ask when unclear   ( ) assume and list the assumptions                             │
│ Routing     (•) auto by difficulty   ( ) fixed roles                     /routing changes it later │
│ Preset       default   cheap   review-only                                   ctrl+s Save as preset │
│                                                                                                    │
│   Role          Agent    Model               Effort   Live quota                                   │
│    ─────────────────────────────────────────────────────────────────────────────────────────────── │
│   Coordinator   Claude   claude-haiku-5-5    low      5h 31%  7d 10% · now                         │
│   Planner       Claude   claude-opus-5-5     high     5h 31%  7d 10% · now                         │
│   Executor      Codex    gpt-fixture         medium   5h 64%  7d 10% · now                         │
│   Tester        Claude   claude-sonnet-5-5   medium   5h 31%  7d 10% · now                         │
│   Reviewer      Agy      gemini-fixture      high     5h 12%  7d 10% · now                         │
│   Coordinator and Executor are required; Planner, Tester and Reviewer can be off.                  │
│                                                                                                    │
│                                                                                                    │
│ enter Start   tab Next field   ←→ Change   ctrl+s Save preset   esc Cancel                         │
╰────────────────────────────────────────────────────────────────────────────────────────────────────╯"#, "\n{out}");
    fx.app.on_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    type_str(&mut fx.app, "frag");
    assert!(render(&mut fx.app, 160, 40).contains("Save roles as preset › frag   enter Save"));
    fx.app.on_key(code(KeyCode::Esc));
    assert_eq!(crew_pane(&render(&mut fx.app, 160, 40), "New session"), out);
    Ok(())
}

#[test]
fn crew_live_picker_updates_in_place_and_retries_with_per_model_efforts() {
    use crate::crew::model::Role;
    let mut fx = fx();
    let fake = crew_catalog_fixture(&mut fx);
    fx.app.on_key(ch('n'));
    let spec = crew_dialog(&mut fx.app).roles[&Role::Tester].clone();
    crew_dialog(&mut fx.app).roles.insert(Role::Reviewer, spec);
    fx.app.on_key(code(KeyCode::Up));
    fx.app.on_key(ch('m'));
    {
        let _fetching = fake.gate.lock().unwrap();
        fx.app.tick_live(crate::model::now_ms());
        let out = render(&mut fx.app, 160, 40);
        assert!(out.contains("Model for Reviewer · Claude") && out.contains("asking Claude…"), "{out}");
        assert!(!out.contains("claude-sonnet-5-5"), "{out}");
        fx.app.on_key(code(KeyCode::Enter));
        assert!(render(&mut fx.app, 160, 40).contains("asking Claude…"));
        *fake.models.lock().unwrap() = Some("fixture offline".into());
    }
    settle_catalogs(&mut fx.app);
    let out = render(&mut fx.app, 160, 40);
    assert!(out.contains("unavailable · fixture offline") && out.contains("r Retry"), "{out}");
    *fake.models.lock().unwrap() = None;
    fx.app.on_key(ch('r'));
    assert!(render(&mut fx.app, 160, 40).contains("asking Claude…"));
    wait_until("retried Claude catalog", || {
        fx.app.tick_live(crate::model::now_ms());
        matches!(fx.app.live.models(AgentKind::Claude), crate::live::State::Ready(..))
    });
    let out = crew_pane(&render(&mut fx.app, 160, 40), "Model for Reviewer · Claude");
    assert!(out.contains("▌ claude-sonnet-5-5 · medium   default") && out.contains("enter Choose effort"), "{out}");
    type_str(&mut fx.app, "invalid model");
    let out = crew_pane(&render(&mut fx.app, 160, 40), "Model for Reviewer · Claude");
    assert!(out.contains("No matches") && !out.contains("claude-sonnet-5-5"), "{out}");
    fx.app.on_key(code(KeyCode::Enter));
    assert!(render(&mut fx.app, 160, 40).contains("No matches"));
    for _ in 0.."invalid model".len() { fx.app.on_key(code(KeyCode::Backspace)); }
    type_str(&mut fx.app, "opus");
    fx.app.on_key(code(KeyCode::Enter));
    let out = crew_pane(&render(&mut fx.app, 160, 40), "Effort for Reviewer · Claude");
    assert!(out.contains("▌ high") && out.contains("  max") && !out.contains("medium"), "{out}");
    fx.app.on_key(code(KeyCode::Down));
    fx.app.on_key(code(KeyCode::Enter));
    let spec = crew_dialog(&mut fx.app).roles[&Role::Reviewer].as_ref().unwrap();
    assert_eq!((spec.model.as_str(), spec.effort.as_str()), ("opus", "max"));
    fx.app.on_key(ch('e'));
    assert!(render(&mut fx.app, 160, 40).contains("▌ max"));
}

#[test]
fn crew_picker_changes_agent_and_create_resolves_empty_model_presets() -> anyhow::Result<()> {
    use crate::crew::{driver::mock::Script, model::{Changes, Role}};
    let mut fx = fx();
    crew_catalog_fixture(&mut fx);
    fx.app.cwd = "~".into();
    fx.app.ctx.cfg.crew.changes = Changes::Off;
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    fx.app.on_key(ch('n'));
    crew_dialog(&mut fx.app).mock_script = Some(Script::default());
    type_str(&mut fx.app, "Agent change");
    fx.app.on_key(code(KeyCode::Up));
    fx.app.on_key(code(KeyCode::Up));
    fx.app.on_key(ch('a'));
    let out = render(&mut fx.app, 160, 40);
    assert!(out.contains("Agent for Tester") && out.contains("▌ Claude") && out.contains("Codex"), "{out}");
    fx.app.on_key(code(KeyCode::Down));
    fx.app.on_key(code(KeyCode::Enter));
    let spec = crew_dialog(&mut fx.app).roles[&Role::Tester].as_ref().unwrap();
    assert_eq!(spec.agent, AgentKind::Codex);
    assert!(spec.model.is_empty() && spec.effort.is_empty());
    assert!(render(&mut fx.app, 160, 40).contains("▌ Tester        Codex    default"));
    settle_catalogs(&mut fx.app);
    let out = render(&mut fx.app, 160, 40);
    assert!(out.contains("▌ Tester        Codex    gpt-fixture") && out.contains("5h 64%"), "{out}");
    fx.app.on_key(code(KeyCode::Enter));
    settle_crew_start(&mut fx.app);
    let Screen::Console(console) = &fx.app.screen else { panic!("crew creation failed: {:?}", crew_dialog(&mut fx.app).error) };
    let roles = crate::crew::db::crew(&fx.app.ctx.store.conn, &console.sid)?.roles;
    for (role, model, effort) in [(Role::Executor, "gpt-fixture", "medium"), (Role::Tester, "gpt-fixture", "medium"),
        (Role::Reviewer, "gemini-fixture", "high"), (Role::Coordinator, "haiku", "low")] {
        let spec = roles[&role].as_ref().unwrap();
        assert_eq!((spec.model.as_str(), spec.effort.as_str()), (model, effort));
    }
    fx.app.shutdown();
    Ok(())
}

#[test]
fn crew_start_names_a_missing_role_model_but_allows_an_unavailable_catalog() -> anyhow::Result<()> {
    use crate::crew::{driver::mock::Script, model::{Changes, Role}};
    let mut fx = fx();
    let fake = crew_catalog_fixture(&mut fx);
    fx.app.cwd = "~".into();
    fx.app.ctx.cfg.crew.changes = Changes::Off;
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    fx.app.on_key(ch('n'));
    type_str(&mut fx.app, "Unavailable model fixture");
    let form = crew_dialog(&mut fx.app);
    form.mock_script = Some(Script::default());
    form.roles.get_mut(&Role::Reviewer).unwrap().as_mut().unwrap().model = "removed-model".into();
    settle_catalogs(&mut fx.app);
    assert!(render(&mut fx.app, 160, 40).contains("removed-model not offered"));
    fx.app.on_key(code(KeyCode::Enter));
    assert!(crew_dialog(&mut fx.app).error.as_ref().unwrap().contains("Reviewer: removed-model not offered by Agy"));
    *fake.models.lock().unwrap() = Some("offline".into());
    fx.app.on_key(code(KeyCode::Esc));
    let now = crate::model::now_ms();
    fx.app.tick_live(now);
    fx.app.on_key(ch('n'));
    type_str(&mut fx.app, "Unavailable model fixture");
    let form = crew_dialog(&mut fx.app);
    form.mock_script = Some(Script::default());
    form.roles.get_mut(&Role::Reviewer).unwrap().as_mut().unwrap().model = "removed-model".into();
    wait_until("unavailable catalog", || {
        fx.app.tick_live(now + 5 * 60_000);
        matches!(fx.app.live.models(AgentKind::Agy), crate::live::State::Unavailable(_))
    });
    let out = render(&mut fx.app, 160, 40);
    assert!(out.contains("removed-model") && !out.contains("not offered"), "{out}");
    fx.app.on_key(code(KeyCode::Enter));
    settle_crew_start(&mut fx.app);
    let Screen::Console(console) = &fx.app.screen else { panic!("crew creation failed: {:?}", crew_dialog(&mut fx.app).error) };
    let roles = crate::crew::db::crew(&fx.app.ctx.store.conn, &console.sid)?.roles;
    assert_eq!(roles[&Role::Reviewer].as_ref().unwrap().model, "removed-model");
    assert!(roles[&Role::Executor].as_ref().unwrap().model.is_empty());
    fx.app.shutdown();
    Ok(())
}

#[test]
fn crew_dialog_and_picker_scroll_at_short_and_narrow_sizes() -> anyhow::Result<()> {
    use crate::live::ModelInfo;
    let mut fx = fx();
    let fake = crew_catalog_fixture(&mut fx);
    let mut catalogs = fake.catalogs.lock().unwrap();
    let claude = catalogs.get_mut(&AgentKind::Claude).unwrap();
    claude.extend((1..=24).map(|i| ModelInfo {
        id: format!("model-{i:02}"), description: "fixture".into(), ..ModelInfo::default()
    }));
    drop(catalogs);
    for i in 1..=20 {
        fx.app.ctx.cfg.crew.presets.insert(format!("preset-{i:02}-long-name"), Default::default());
    }
    fx.app.on_key(ch('n'));
    for _ in 0..7 { fx.app.on_key(code(KeyCode::Down)); }
    fx.app.on_key(code(KeyCode::Left)); // Last preset is scrolled into the same row.
    for (w, h) in [(160, 8), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        let preset = out.lines().find(|line| line.contains("Preset") && line.contains("preset-20")).unwrap_or_else(|| panic!("{out}"));
        assert!(!preset.contains("review-only") && out.contains("enter Start"), "{out}");
    }
    fx.app.on_key(code(KeyCode::Down));
    settle_catalogs(&mut fx.app);
    fx.app.on_key(ch('m'));
    for _ in 0..24 { fx.app.on_key(code(KeyCode::Down)); }
    for (w, h) in [(160, 8), (60, 16), (50, 30)] {
        let out = render(&mut fx.app, w, h);
        assert!(out.contains("▌ model-24") && out.contains("enter Apply"), "{out}");
    }
    fx.app.on_key(code(KeyCode::Enter));
    let roles = &crew_dialog(&mut fx.app).roles;
    let coordinator = roles[&crate::crew::model::Role::Coordinator].as_ref().unwrap();
    assert_eq!((coordinator.model.as_str(), coordinator.effort.as_str()), ("model-24", ""));
    Ok(())
}

#[path = "crew_role_tests.rs"]
mod crew_role_tests;

#[path = "crew_screens_tests.rs"]
mod crew_screens_tests;

#[test]
fn message_lists_filter_insert_and_attach_without_using_the_clipboard() -> anyhow::Result<()> {
    use crate::crew::engine::Command;
    use super::console::{Action, Console};
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Message lists")?;
    let root = fx.dir.path();
    let file = root.join("notes here.txt");
    let image = root.join("preview.gif");
    let protected = root.join(".env.preview.gif");
    std::fs::write(&file, "")?;
    std::fs::write(&image, b"GIF89a\x02\0\x03\0")?;
    std::fs::write(&protected, b"GIF89a\x02\0\x03\0")?;
    let ctx = &fx.app.ctx;
    let mut console = Console::open(ctx, sid, false)?;
    let enter = code(KeyCode::Enter);

    console.paste(ctx, "/quest")?;
    assert!(console.key(ctx, enter)?.is_none());
    console.key(ctx, code(KeyCode::Down))?;
    assert!(matches!(console.key(ctx, enter)?, Some(Action::Command(Command::Questions(crate::crew::model::Questions::Assume)))));
    console.submitted(1);

    console.paste(ctx, "@exe")?;
    console.key(ctx, code(KeyCode::Tab))?;
    assert_eq!(console.draft(), "@executor ");
    console.paste(ctx, "Read @notes")?;
    wait_for(|| Ok(!console.poll_message(ctx)?))?;
    console.key(ctx, enter)?;
    assert_eq!(console.draft(), "@executor Read \"./notes here.txt\" ");
    assert!(console.paste(ctx, protected.to_str().unwrap()).unwrap_err().to_string().contains("protected"));

    console.paste(ctx, "@preview")?;
    wait_for(|| Ok(!console.poll_message(ctx)?))?;
    console.key(ctx, enter)?;
    assert_eq!(console.image_labels(), " [image 1 · 2x3]");
    console.key(ctx, code(KeyCode::Home))?;
    console.key(ctx, code(KeyCode::Backspace))?;
    assert!(console.image_labels().is_empty());
    console.paste(ctx, image.to_str().unwrap())?;
    assert!(matches!(console.key(ctx, enter)?, Some(Action::Command(Command::ImageMessage(text, images)))
        if text == "@executor Read \"./notes here.txt\" " && images.len() == 1));
    Ok(())
}

#[test]
fn message_menu_edge_cases_and_relative_image_pastes() -> anyhow::Result<()> {
    use crate::crew::{config::CrewConfig, driver::mock::Script, engine::{Command, Engine, NewCrew}, model::Changes};
    use super::console::{Action, Console};
    let mut fx = fx();
    fx.app.ctx.store = Store::open(&fx.app.ctx.paths.db)?;
    let root = fx.dir.path();
    let work = root.join("work");
    std::fs::create_dir_all(&work)?;
    std::fs::write(root.join("preview.gif"), b"GIF89a\x02\0\x03\0")?;
    std::fs::write(work.join("preview.gif"), b"GIF89a\x02\0\x03\0")?;
    std::fs::write(work.join(".env.preview.gif"), b"GIF89a\x02\0\x03\0")?;
    let paths = fx.app.ctx.paths.clone();
    let script = Script::default();
    let engine = Engine::create(Store::open(&paths.db)?, paths,
        CrewConfig { changes: Changes::Off, ..CrewConfig::default() }, script.clone(), NewCrew {
            title: "Menu edge cases", goal: "Keep it visible", folder: &work, preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    let sid = engine.id().to_owned();
    fx.app.crew_mock = Some(script);
    let enter = code(KeyCode::Enter);

    // a) Relative ./preview.gif attaches; ../preview.gif and .env.preview.gif are rejected.
    let mut console = Console::open(&fx.app.ctx, sid.clone(), false)?;
    console.paste(&fx.app.ctx, "./preview.gif")?;
    assert_eq!(console.image_labels(), " [image 1 · 2x3]");
    assert!(console.paste(&fx.app.ctx, "../preview.gif").is_err());
    assert!(console.paste(&fx.app.ctx, ".env.preview.gif").unwrap_err().to_string().contains("protected"));
    console.key(&fx.app.ctx, code(KeyCode::Backspace))?;
    assert!(console.image_labels().is_empty());

    // b) Empty @ mention list still lets Enter send Command::Message.
    for c in "ping @nobody".chars() { console.key(&fx.app.ctx, ch(c))?; }
    wait_for(|| Ok(!console.poll_message(&fx.app.ctx)?))?;
    assert!(matches!(console.key(&fx.app.ctx, enter)?,
        Some(Action::Command(Command::Message(text))) if text == "ping @nobody"));
    console.submitted(1);

    // c) Typing /pause and pressing BackTab closes the slash menu and focuses the panel.
    fx.app.screen = Screen::Console(Box::new(console));
    for c in "/pause".chars() {
        let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
        console.key(&fx.app.ctx, ch(c))?;
    }
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("Pause crew"), "{out}");
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    assert!(console.key(&fx.app.ctx, code(KeyCode::BackTab))?.is_none());
    let out = render(&mut fx.app, 120, 30);
    assert!(out.contains("tab Input") && !out.contains("Pause crew"), "{out}");
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    assert!(console.key(&fx.app.ctx, enter)?.is_none());

    // d) Toggling F4 off while a slash menu is open closes it so Enter submits Command::Answer.
    let id = crew_wait(&fx, &sid, serde_json::json!({"Question":{"id":0,"asking":{"role":"executor"},"text":"Confirm?","options":[]}}),
        ("ask_user", "Confirm?", serde_json::json!(null)))?;
    let mut console = Console::open(&fx.app.ctx, sid, false)?;
    console.key(&fx.app.ctx, code(KeyCode::F(4)))?;
    for c in "/pa".chars() { console.key(&fx.app.ctx, ch(c))?; }
    console.key(&fx.app.ctx, code(KeyCode::F(4)))?;
    for c in "yes".chars() { console.key(&fx.app.ctx, ch(c))?; }
    assert!(matches!(console.key(&fx.app.ctx, enter)?,
        Some(Action::Reply(Command::Answer(answer), reply)) if answer == "yes" && reply == id));
    Ok(())
}

#[test]
fn crew_plan_header_prefers_role_model_over_turn_default() -> anyhow::Result<()> {
    use crate::crew::{db::{self, EventInput}, model::{Role, TaskInput}};
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Plan model fixture")?;
    let db = &fx.app.ctx.store.conn;
    db::add_tasks(db, &sid, &[TaskInput {
        title: "Plan task".into(), details_md: "Check model".into(), verify_md: "Verify model".into(),
    }])?;
    let turn = db::event(db, &sid, EventInput {
        kind: "turn", role: Some(Role::Planner), task: None, parent: None,
        text: "Plan the work", payload: json!({"agent": "claude", "model": "default", "effort": "high"}),
    })?;
    db::event(db, &sid, EventInput {
        kind: "role_model", role: Some(Role::Planner), task: None, parent: Some(turn),
        text: "", payload: json!({"model": "claude-opus-5-5"}),
    })?;
    db::event(db, &sid, EventInput {
        kind: "plan", role: Some(Role::Planner), task: None, parent: Some(turn),
        text: "Planner submitted a plan", payload: json!({"first": 1, "last": 1}),
    })?;
    fx.app.reload();
    fx.app.sel = fx.app.sessions.iter().position(|row| row.id == sid).unwrap();
    fx.app.on_key(code(KeyCode::Enter));
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(ch('2'));
    let out = render(&mut fx.app, 120, 30);
    let header = out.lines().find(|line| line.contains("Plan v1")).unwrap_or_else(|| panic!("{out}"));
    assert!(header.contains("claude-opus-5-5") && !header.contains("default"), "{header}\n{out}");
    Ok(())
}

#[test]
fn crew_answer_preserves_indentation_and_trailing_spaces() -> anyhow::Result<()> {
    use super::console::{Action, Console};
    use crate::crew::engine::Command;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Answer whitespace")?;
    let mut console = Console::open(&fx.app.ctx, sid.clone(), false)?;
    let waiting = json!({"Question":{"id":0,"asking":{"role":"executor"},"text":"Which line?","options":[]}});
    let id = crew_wait(&fx, &sid, waiting, ("ask_user", "Which line?", json!(null)))?;
    console.refresh(&fx.app.ctx)?;
    let line = "    return value  ";
    console.paste(&fx.app.ctx, line)?;
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
        Some(Action::Reply(Command::Answer(answer), request)) if answer == line && request == id));
    Ok(())
}

#[test]
fn crew_question_mark_follows_card_and_panel_focus() -> anyhow::Result<()> {
    use super::console::{Action, Console};
    use crate::crew::engine::Command;
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Card focus")?;
    let id = crew_wait(&fx, &sid, json!({"User":{"id":0,"continuation":{"role":"coordinator"}}}),
        ("ask_user", "Confirm?", json!(null)))?;
    fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid.clone(), false)?));
    type_str(&mut fx.app, "Why?");
    assert!(fx.app.dialog.is_none());
    fx.app.on_key(code(KeyCode::F(4)));
    type_str(&mut fx.app, "/steer ready?");
    assert!(fx.app.dialog.is_none());
    let Screen::Console(console) = &mut fx.app.screen else { unreachable!() };
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
        Some(Action::Command(Command::Steer(text))) if text == "ready?"));
    console.key(&fx.app.ctx, code(KeyCode::F(4)))?;
    assert!(matches!(console.key(&fx.app.ctx, code(KeyCode::Enter))?,
        Some(Action::Reply(Command::Answer(text), reply)) if text == "Why?" && reply == id));
    fx.app.on_key(code(KeyCode::Tab));
    fx.app.on_key(ch('?'));
    assert!(matches!(fx.app.dialog, Some(Dialog::Help)));
    fx.app.on_key(code(KeyCode::Esc));
    crew_wait(&fx, &sid, json!({"Permission":{"id":0,"request":"edit","description":"Edit sample"}}),
        ("permission", "Edit sample", json!(null)))?;
    fx.app.screen = Screen::Console(Box::new(Console::open(&fx.app.ctx, sid, false)?));
    fx.app.on_key(ch('?'));
    assert!(matches!(fx.app.dialog, Some(Dialog::Help)));
    Ok(())
}

#[test]
fn mouse_setting_defaults_on_and_persists_without_losing_comments() -> anyhow::Result<()> {
    let mut fx = fx();
    let path = fx.app.ctx.paths.config_dir.join("config.toml");
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, "[frag]\n# keep this\n")?;
    fx.app.on_key(ch(','));
    fx.app.on_key(code(KeyCode::Left));
    assert!(render(&mut fx.app, 120, 30).contains("Mouse on"));
    fx.app.on_key(ch('m'));
    assert!(render(&mut fx.app, 120, 30).contains("Mouse off"));
    let saved = std::fs::read_to_string(&path)?;
    assert!(saved.contains("# keep this") && saved.contains("mouse = false"));
    fx.app.on_key(ch('m'));
    assert!(render(&mut fx.app, 120, 30).contains("Mouse on"));
    Ok(())
}

#[test]
fn suspend_leaves_the_hosted_crew_running() -> anyhow::Result<()> {
    let mut fx = fx();
    assert!(fx.app.can_suspend());
    hosted_sleeping_crew(&mut fx, "Ctrl+Z")?;
    assert!(!fx.app.can_suspend());
    assert!(render(&mut fx.app, 60, 16).contains("Pause the crew"));
    assert!(fx.app.crew_host.is_running());
    fx.app.shutdown();
    Ok(())
}

#[test]
fn suspend_respects_custom_bindings_and_key_capture() {
    let mut fx = fx();
    let key = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert!(super::should_suspend(&fx.app, key));
    fx.app.ctx.cfg.keys.new = "ctrl+z".into();
    assert!(!super::should_suspend(&fx.app, key));
    fx.app.ctx.cfg.keys = Default::default();
    fx.app.on_key(ch(','));
    let Some(Dialog::Settings(st)) = &mut fx.app.dialog else { panic!() };
    st.capturing_key = Some(crate::config::KeyAction::New);
    assert!(!super::should_suspend(&fx.app, key));
}

fn mouse_at(app: &mut App, kind: crossterm::event::MouseEventKind, at: (u16, u16)) {
    app.on_mouse(crossterm::event::MouseEvent { kind, column: at.0, row: at.1, modifiers: KeyModifiers::NONE });
}

fn click(app: &mut App, at: (u16, u16)) {
    use crossterm::event::{MouseButton::Left, MouseEventKind::*};
    mouse_at(app, Down(Left), at);
    mouse_at(app, Up(Left), at);
}

fn locate(app: &mut App, needle: &str) -> (u16, u16) {
    let buf = render_buffer(app, 120, 30);
    for y in 0..30 {
        let line = (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>();
        if let Some(i) = line.find(needle) { return (line[..i].chars().count() as u16, y); }
    }
    panic!("missing {needle} in {}", buffer_text(&buf))
}

#[test]
fn mouse_list_footer_modal_and_resize() {
    use crossterm::event::{MouseButton::Left, MouseEventKind::*};
    let mut fx = fx();
    let app = &mut fx.app;
    let second_title = app.sessions[1].title.clone();
    let second = locate(app, &second_title);
    click(app, second);
    assert_eq!(app.sel, 1);
    mouse_at(app, ScrollDown, second);
    assert_eq!(app.sel, 1);
    mouse_at(app, ScrollUp, second);
    assert_eq!(app.sel, 0);
    let at = locate(app, "New crew");
    mouse_at(app, Down(Left), at);
    render(app, 50, 16);
    mouse_at(app, Up(Left), at);
    assert!(app.dialog.is_none());
    let at = locate(app, "New crew");
    click(app, at);
    type_str(app, "draft");
    render(app, 120, 30);
    click(app, (0, 0));
    assert!(matches!(&app.dialog, Some(Dialog::CrewNew(form)) if form.title.text() == "draft"));
    app.on_key(code(KeyCode::Esc));
    let tab = locate(app, "Archived");
    click(app, tab);
    assert_eq!(app.view, View::Archived);
}

#[test]
fn mouse_double_click_opens_one_row() {
    let mut fx = fx();
    let app = &mut fx.app;
    let at = locate(app, "Fix the pelican bug");
    click(app, at);
    render(app, 120, 30);
    click(app, at);
    assert!(matches!(app.dialog, Some(Dialog::CrewNew(_))));
}

#[test]
fn mouse_delete_requires_release_on_the_same_request() {
    use crossterm::event::{MouseButton::Left, MouseEventKind::*};
    let mut fx = fx();
    let app = &mut fx.app;
    app.on_key(ch('d'));
    let at = locate(app, "enter y Trash");
    mouse_at(app, Down(Left), at);
    mouse_at(app, Up(Left), (1, 1));
    assert!(matches!(app.dialog, Some(Dialog::Delete(_))));
    mouse_at(app, Down(Left), at);
    app.on_key(code(KeyCode::Esc));
    app.on_key(code(KeyCode::Down));
    app.on_key(ch('d'));
    render(app, 120, 30);
    mouse_at(app, Up(Left), at);
    assert!(matches!(app.dialog, Some(Dialog::Delete(_))));
    click(app, at);
    assert!(app.dialog.is_none());
    assert_eq!(app.sessions.len(), 1);
}

#[test]
fn mouse_search_and_rename_use_display_cells() {
    let mut fx = fx();
    let app = &mut fx.app;
    app.on_key(ch('/'));
    type_str(app, "Z界👩‍💻abc");
    render(app, 120, 30);
    click(app, (9, 3));
    app.on_key(ch('X'));
    assert_eq!(app.search.as_ref().unwrap().query.text(), "Z界👩‍💻Xabc");
    app.on_key(code(KeyCode::Esc));
    app.on_key(ch('e'));
    let at = locate(app, "Title");
    click(app, (at.0 + 11, at.1));
    app.on_key(ch('X'));
    assert!(matches!(&app.dialog, Some(Dialog::Rename(d)) if d.title.starts_with('X')));
}

#[test]
fn mouse_help_preserves_search_and_arrow_hits_match_glyphs() {
    let mut fx = fx();
    let app = &mut fx.app;
    app.on_key(ch('/'));
    type_str(app, "docs");
    let at = locate(app, "? Keys");
    click(app, at);
    assert!(matches!(app.dialog, Some(Dialog::Help)));
    app.on_key(code(KeyCode::Esc));
    assert_eq!(app.search.as_ref().unwrap().query.text(), "docs");
    app.on_key(code(KeyCode::Esc));
    app.on_key(ch(','));
    let at = locate(app, "←→");
    click(app, (at.0 + 1, at.1));
    assert!(matches!(&app.dialog, Some(Dialog::Settings(s)) if s.tab == crate::settings::Tab::Skills));
}

#[test]
fn mouse_new_crew_changes_fields_and_keeps_bypass_typed() {
    let mut fx = fx();
    let app = &mut fx.app;
    app.on_key(ch('n'));
    let at = locate(app, "bypass");
    click(app, at);
    assert!(matches!(&app.dialog, Some(Dialog::CrewNew(d)) if d.approvals == crate::crew::model::Approvals::Bypass));
    let at = locate(app, "Title");
    click(app, at);
    type_str(app, "Draft");
    let at = locate(app, "Folder");
    click(app, at);
    assert!(matches!(&app.dialog, Some(Dialog::CrewNew(d)) if d.title.text() == "Draft"));
}

#[test]
fn mouse_console_tabs_and_wrapped_message_preserve_the_draft() -> anyhow::Result<()> {
    let mut fx = fx();
    crew_fixture(&mut fx, "Mouse console")?;
    let app = &mut fx.app;
    app.reload();
    app.on_key(code(KeyCode::Enter));
    let roles = locate(app, "4 Roles");
    click(app, roles);
    assert!(render(app, 120, 30).contains("Subagents"));
    let chat = locate(app, "1 Chat");
    click(app, chat);
    let at = locate(app, "› to Coordinator");
    click(app, at);
    app.on_paste("first\n界👩‍💻last");
    let (x, y) = locate(app, "first");
    click(app, (x + 2, y + 1));
    app.on_key(ch('X'));
    let Screen::Console(c) = &app.screen else { panic!() };
    assert_eq!(c.draft(), "first\n界👩‍💻Xlast");
    Ok(())
}

#[test]
fn mouse_card_requires_one_rendered_request_per_gesture() -> anyhow::Result<()> {
    use super::{console::{Action, Pointer}, mouse::Target};
    use crate::crew::engine::Command;
    use crossterm::event::{MouseEvent, MouseButton::Left, MouseEventKind::*};
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Mouse approval")?;
    let request = |fx: &Fx, name: &str| crew_wait(fx, &sid,
        json!({"Permission":{"id":0,"request":name,"path":"a.rs","remember_path":true}}),
        ("permission", "Write a", json!(1)));
    request(&fx, "first")?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let at = locate(&mut fx.app, "Allow ");
    let up = MouseEvent { kind: Up(Left), column: at.0, row: at.1, modifiers: KeyModifiers::NONE };
    mouse_at(&mut fx.app, Down(Left), at);
    let id = request(&fx, "second")?;
    let Screen::Console(c) = &mut fx.app.screen else { panic!() };
    c.refresh(&fx.app.ctx)?;
    assert_eq!(locate(&mut fx.app, "Allow "), at);
    assert!(fx.app.mouse.gesture(up).is_none());
    mouse_at(&mut fx.app, Down(Left), at);
    let Some((Target::Console(p @ Pointer::Permission(1)), false)) = fx.app.mouse.gesture(up) else { panic!() };
    let Screen::Console(c) = &mut fx.app.screen else { panic!() };
    assert!(matches!(c.pointer(&fx.app.ctx, p, false)?, Some(Action::Reply(Command::Permission(true), reply)) if reply == id));
    request(&fx, "third")?;
    let Screen::Console(c) = &mut fx.app.screen else { panic!() };
    c.refresh(&fx.app.ctx)?;
    assert_eq!(locate(&mut fx.app, "Allow "), at);
    mouse_at(&mut fx.app, Down(Left), at);
    assert!(fx.app.mouse.gesture(up).is_none());
    Ok(())
}

#[test]
fn mouse_double_click_cannot_answer_two_questions() -> anyhow::Result<()> {
    use crossterm::event::{MouseEvent, MouseButton::Left, MouseEventKind::*};
    use serde_json::json;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Mouse question")?;
    let question = |fx: &Fx, text: &str| crew_wait(fx, &sid,
        json!({"Question":{"id":0,"asking":{"role":"executor"},"text":text,"options":["first option","second option"]}}),
        ("ask_user", text, json!(null)));
    question(&fx, "Choose one")?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    let frame = render(&mut fx.app, 120, 30);
    assert!(!frame.contains("1-0 Option") && frame.contains("1-2 Option"));
    let caption = locate(&mut fx.app, "Option ");
    mouse_at(&mut fx.app, Down(Left), caption);
    assert!(fx.app.mouse.gesture(MouseEvent { kind: Up(Left), column: caption.0, row: caption.1, modifiers: KeyModifiers::NONE }).is_none());
    let at = locate(&mut fx.app, "first option");
    let up = MouseEvent { kind: Up(Left), column: at.0, row: at.1, modifiers: KeyModifiers::NONE };
    mouse_at(&mut fx.app, Down(Left), at);
    assert!(fx.app.mouse.gesture(up).is_some());
    question(&fx, "Choose two")?;
    let Screen::Console(c) = &mut fx.app.screen else { panic!() };
    c.refresh(&fx.app.ctx)?;
    assert_eq!(locate(&mut fx.app, "first option"), at);
    mouse_at(&mut fx.app, Down(Left), at);
    assert!(fx.app.mouse.gesture(up).is_none());
    Ok(())
}

#[test]
fn mouse_wheel_scrolls_chat_while_typing_and_stops() -> anyhow::Result<()> {
    use crate::crew::db::{self, EventInput};
    use crossterm::event::MouseEventKind::*;
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Mouse scrolling")?;
    let text = (0..100).map(|i| format!("point{i:02}")).collect::<Vec<_>>().join("\n");
    db::event(&fx.app.ctx.store.conn, &sid, EventInput { kind: "user", role: None, task: None,
        parent: None, text: &text, payload: serde_json::Value::Null })?;
    let app = &mut fx.app;
    app.reload();
    app.on_key(code(KeyCode::Enter));
    let at = locate(app, "point99");
    for _ in 0..50 { mouse_at(app, ScrollUp, at); }
    let top = render(app, 120, 30);
    assert!(top.contains("point00") && !top.contains("point99"));
    mouse_at(app, ScrollUp, at);
    assert_eq!(render(app, 120, 30), top);
    app.on_key(ch('X'));
    for _ in 0..50 { mouse_at(app, ScrollDown, at); }
    assert!(render(app, 120, 30).contains("point99"));
    let Screen::Console(c) = &app.screen else { panic!() };
    assert_eq!(c.draft(), "X");
    Ok(())
}

#[test]
fn mouse_pause_keeps_draft() -> anyhow::Result<()> {
    use super::console::{Action, Pointer};
    use crate::crew::engine::Command;
    let mut fx = fx();
    crew_fixture(&mut fx, "Mouse pause")?;
    fx.app.reload();
    fx.app.on_key(code(KeyCode::Enter));
    fx.app.on_paste("keep this");
    let Screen::Console(c) = &mut fx.app.screen else { panic!() };
    assert!(matches!(c.pointer(&fx.app.ctx, Pointer::Pause, false)?, Some(Action::Command(Command::Pause))));
    c.submitted(1);
    assert_eq!(c.draft(), "keep this");
    Ok(())
}

#[test]
fn mouse_attach_targets_stop_at_last_painted_row() {
    let mut fx = fx();
    let app = &mut fx.app;
    let targets = (0..15).map(|i| {
        let mut row = app.sessions[0].clone();
        row.title = format!("Row target {i}");
        row
    }).collect();
    app.dialog = Some(Dialog::Pick(PickForm { stage: PickStage::Target, segs: Vec::new(), seg_sel: 0, targets, sel: 0 }));
    let (x, y) = locate(app, "Row target 10");
    click(app, (x, y + 1));
    assert!(matches!(&app.dialog, Some(Dialog::Pick(p)) if p.sel == 0));
    click(app, (x, y));
    assert!(matches!(&app.dialog, Some(Dialog::Pick(p)) if p.sel == 10));
    for (w, h) in [(160, 8), (32, 8), (50, 30)] {
        let out = render(app, w, h);
        assert!(out.contains("Row target 10"), "{out}");
    }
}

fn drag(app: &mut App, from: (u16, u16), to: (u16, u16)) {
    use crossterm::event::{MouseButton::Left, MouseEventKind::*};
    mouse_at(app, Down(Left), from);
    mouse_at(app, Drag(Left), to);
    mouse_at(app, Up(Left), to);
}

#[test]
fn selection_chat_copies_logical_messages_and_scrolls_at_edges() -> anyhow::Result<()> {
    use crate::crew::{db::{self, EventInput}, model::Role};
    use crossterm::event::{MouseButton::Left, MouseEventKind::*};
    let mut fx = fx();
    let (sid, _) = crew_fixture(&mut fx, "Copy")?;
    let text = (0..45).map(|i| format!("point{i:02}")).collect::<Vec<_>>().join("\n");
    let prompt = format!("prompt {}endprompt", "👩‍💻界 ".repeat(20));
    let reply = format!("answer {}finalword", "long word ".repeat(12));
    let app = &mut fx.app;
    for (kind, role, content) in [("user", None, &text), ("user", None, &prompt), ("message", Some(Role::Coordinator), &reply)] {
        db::event(&app.ctx.store.conn, &sid, EventInput { kind, role, task: None,
            parent: None, text: content, payload: serde_json::Value::Null })?;
    }
    app.reload();
    app.on_key(code(KeyCode::Enter));
    let start = locate(app, "prompt ");
    let end = locate(app, "finalword");
    drag(app, start, (end.0 + 8, end.1));
    let expected = format!("{prompt}\n{reply}");
    assert_eq!(app.mouse.selection.text(), Some(expected.as_str()));
    render(app, 120, 30);
    assert!(app.mouse.selection.text().is_some());
    app.on_key(code(KeyCode::Esc));
    assert!(app.mouse.selection.text().is_none());
    assert!(matches!(app.screen, Screen::Console(_)));
    let last = locate(app, "point44");
    mouse_at(app, Down(Left), (last.0 + 6, last.1));
    mouse_at(app, Drag(Left), (0, 0));
    for n in 0..50 {
        app.scroll_selection(std::time::Instant::now() + std::time::Duration::from_millis(n * 60));
        render_buffer(app, 120, 30);
    }
    mouse_at(app, Up(Left), (0, 0));
    assert_eq!(app.mouse.selection.text(), Some(format!("Keep it visible\n{text}").as_str()));
    Ok(())
}

#[test]
fn selection_does_not_activate_controls_or_edit_inputs() {
    use crossterm::event::{MouseButton::Left, MouseEventKind::*};
    let mut fx = fx();
    let app = &mut fx.app;
    let button = locate(app, "New crew");
    mouse_at(app, Down(Left), button);
    mouse_at(app, Drag(Left), (1, 1));
    mouse_at(app, Up(Left), button);
    assert!(app.dialog.is_none());
    let title = app.sessions[1].title.clone();
    let at = locate(app, &title);
    drag(app, at, (at.0 + 1, at.1));
    assert_eq!(app.sel, 0);
    assert!(app.mouse.selection.text().is_some());
    app.on_key(ch('/'));
    type_str(app, "findtext");
    let at = locate(app, "findtext");
    drag(app, at, (at.0 + 3, at.1));
    assert_eq!(app.mouse.selection.text(), Some("find"));
    app.on_key(ch('!'));
    render(app, 120, 30);
    assert!(app.mouse.selection.text().is_none());
    assert_eq!(app.search.as_ref().unwrap().query.text(), "findtext!");
}


#[test]
fn selection_detail_help_and_wrapped_draft() -> anyhow::Result<()> {
    let mut fx = fx();
    fx.app.sel = fx.app.sessions.iter().position(|s| s.id == fx.claude_sid).unwrap();
    fx.app.on_key(ch('v'));
    let at = locate(&mut fx.app, "find the pelican bug");
    drag(&mut fx.app, at, (at.0 + 19, at.1));
    assert_eq!(fx.app.mouse.selection.text(), Some("find the pelican bug"));
    fx.app.on_key(code(KeyCode::Esc));
    fx.app.on_key(code(KeyCode::Esc));
    fx.app.dialog = Some(Dialog::Help);
    let at = locate(&mut fx.app, "Shift+drag");
    drag(&mut fx.app, at, (at.0 + 9, at.1));
    assert_eq!(fx.app.mouse.selection.text(), Some("Shift+drag"));
    fx.app.on_key(code(KeyCode::Esc));
    assert!(matches!(fx.app.dialog, Some(Dialog::Help)));
    fx.app.on_key(code(KeyCode::Esc));
    let (sid, _) = crew_fixture(&mut fx, "Draft")?;
    let app = &mut fx.app;
    app.screen = Screen::Console(Box::new(super::console::Console::open(&app.ctx, sid, false)?));
    app.on_paste("first\n界👩‍💻last");
    let start = locate(app, "first");
    drag(app, start, (start.0 + 6, start.1 + 1));
    assert_eq!(app.mouse.selection.text(), Some("first\n界👩‍💻last"));
    Ok(())
}

#[test]
fn selection_double_and_triple_click_survive_panel_focus() -> anyhow::Result<()> {
    let mut f = fx();
    let (sid, _) = crew_fixture(&mut f, "Word click")?;
    let app = &mut f.app;
    app.screen = Screen::Console(Box::new(super::console::Console::open(&app.ctx, sid, false)?));
    for expected in [None, Some("Keep"), Some("Keep it visible")] {
        let at = locate(app, "Keep it visible");
        click(app, at);
        assert_eq!(app.mouse.selection.text(), expected);
    }
    Ok(())
}

#[test]
fn selection_request_text_excludes_buttons_and_drag_never_allows() -> anyhow::Result<()> {
    use serde_json::json;
    use crossterm::event::{MouseButton::Left, MouseEventKind::*};
    let mut f = fx();
    let (sid, _) = crew_fixture(&mut f, "Approval")?;
    crew_wait(&f, &sid, json!({"Permission":{"id":0,"request":"file","path":"a.rs","remember_path":true}}),
        ("permission", "Write sample", json!(1)))?;
    let app = &mut f.app;
    app.reload();
    app.on_key(code(KeyCode::Enter));
    let allow = locate(app, "Allow ");
    let buf = render_buffer(app, 120, 30);
    let at = (0..allow.1).rev().find_map(|y| {
        let line = (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>();
        line.find("Write sample").map(|i| (line[..i].chars().count() as u16, y))
    }).expect("request text");
    drag(app, at, (119, 29));
    assert_eq!(app.mouse.selection.text(), Some("Write sample · a.rs"));
    mouse_at(app, Down(Left), allow);
    mouse_at(app, Drag(Left), at);
    mouse_at(app, Up(Left), allow);
    assert!(render(app, 120, 30).contains("Allow "));
    mouse_at(app, Down(Left), allow);
    let release = crossterm::event::MouseEvent { kind: Up(Left), column: allow.0 + 1,
        row: allow.1, modifiers: KeyModifiers::NONE };
    assert!(app.mouse.gesture(release).is_none());
    Ok(())
}

#[test]
fn selection_avoids_the_prefix_of_a_scrolled_search() {
    let mut f = fx();
    let app = &mut f.app;
    app.on_key(ch('/'));
    type_str(app, &"abc".repeat(60));
    let at = locate(app, "/ ");
    drag(app, at, (at.0 + 5, at.1));
    assert!(app.mouse.selection.text().is_none());
    drag(app, (at.0 + 2, at.1), (at.0 + 5, at.1));
    assert_eq!(app.mouse.selection.text().unwrap().len(), 4);
    drag(app, (at.0 + 5, at.1), (0, at.1));
    assert_eq!(app.mouse.selection.text().unwrap().len(), 4);
}

#[test]
fn selection_never_includes_workspace_badges() {
    let mut f = fx();
    let app = &mut f.app;
    add_remote_ws(app, "frag-team", "https://hub.example.com", "rw");
    let title = "Example title that must be cropped before any badge";
    let sid = app.ctx.store.create_session_in(title, "/work/team", "frag", "frag-team", "rw").unwrap();
    app.ctx.store.set_session_sync_status(&sid, "secret_blocked").unwrap();
    app.workspace = "frag-team".into();
    app.reload();
    let at = locate(app, "Example");
    let badge = locate(app, "[secret blocked]");
    drag(app, badge, (badge.0 + 3, badge.1));
    assert!(app.mouse.selection.text().is_none());
    drag(app, at, (119, at.1));
    assert!(app.mouse.selection.text().unwrap().ends_with('…'));
}

#[test]
fn selection_scrolls_titles_without_selecting_or_opening_a_session() {
    use crossterm::event::{MouseButton::Left, MouseEventKind::*};
    let mut f = fx();
    let app = &mut f.app;
    let sample = app.sessions[0].clone();
    app.sessions = (0..60).map(|i| {
        let mut row = sample.clone();
        row.id = format!("fixture{i}");
        row.title = format!("Sample {i:02}");
        row
    }).collect();
    app.sel = 0;
    let at = locate(app, "Sample 00");
    mouse_at(app, Down(Left), at);
    mouse_at(app, Drag(Left), (119, 29));
    for n in 0..3 {
        app.scroll_selection(std::time::Instant::now() + std::time::Duration::from_millis(n * 60));
        render_buffer(app, 120, 30);
    }
    mouse_at(app, Up(Left), (119, 29));
    assert!(app.mouse.selection.text().unwrap().contains("Sample 24"));
    assert_eq!(app.sel, 0);
    render_buffer(app, 120, 30);
    let at = (90, at.1);
    mouse_at(app, Down(Left), at);
    render_buffer(app, 120, 30);
    mouse_at(app, Up(Left), at);
    assert_eq!(app.sel, 3);
    assert!(matches!(app.screen, Screen::List));
}

#[test]
fn selection_stays_within_one_column_of_short_crew_help() -> anyhow::Result<()> {
    let mut f = fx();
    let (sid, _) = crew_fixture(&mut f, "Help text")?;
    let app = &mut f.app;
    app.screen = Screen::Console(Box::new(super::console::Console::open(&app.ctx, sid, false)?));
    app.dialog = Some(Dialog::Help);
    let b = render_buffer(app, 160, 8);
    let at = (0..8).find_map(|y| {
        let line = (0..160).map(|x| b[(x, y)].symbol()).collect::<String>();
        line.find("Shift + drag").map(|i| (line[..i].chars().count() as u16, y))
    }).unwrap();
    drag(app, at, (159, at.1));
    let copied = app.mouse.selection.text().unwrap();
    assert!(copied.starts_with("Shift + drag") && copied.len() < 64, "{copied}");
    Ok(())
}

#[test]
fn short_help_keeps_exit_hint_without_mouse() {
    let mut f = fx();
    f.app.ctx.cfg.frag.mouse = false;
    f.app.dialog = Some(Dialog::Help);
    assert!(render(&mut f.app, 60, 12).contains("Quit / back"));
}

#[test]
fn selection_crossing_search_groups_only_copies_snippets() {
    let mut f = fx();
    let app = &mut f.app;
    app.on_key(ch('/'));
    type_str(app, "the");
    let mut rows = ["find the pelican bug", "write the docs"].map(|s| (locate(app, s), s));
    rows.sort_by_key(|r| r.0.1);
    let [((x, y), first), ((a, b), second)] = rows;
    drag(app, (x, y), (a + second.len() as u16 - 1, b));
    assert_eq!(app.mouse.selection.text(), Some(format!("{first}\n{second}").as_str()));
}
