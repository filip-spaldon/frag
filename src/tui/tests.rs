//! Render tests (ratatui TestBackend) and key-handling state tests over an in-memory store.

use super::app::*;
use super::crew_window::NewCrew;
use super::ui;
use crate::crew::db::{self, Kind};
use crate::crew::def::{CrewDef, Mode};
use crate::host::{AttachEnd, HostInfo, RunState};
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
    fx_on_disk(false)
}

fn fx_on_disk(on_disk: bool) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_home(dir.path());
    paths.ensure().unwrap();
    let store = if on_disk { Store::open(&paths.db) } else { Store::open_in_memory() }.unwrap();
    let mut tool = item("3", ItemKind::Tool, "", false);
    tool.text = None;
    tool.tool = Some(ToolCall { call_id: "c1".into(), name: "Bash".into(), input: "{}".into(), marker: "Bash ls".into(), ..Default::default() });
    let a_path = paths.agent_root(AgentKind::Claude).join("projects/w/a1.jsonl");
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
    let mut ctx = Ctx { paths, cfg: Config::default(), store };
    // The default ones are real agents.
    ctx.cfg.memory.llm_command.clear();
    ctx.cfg.memory.llm_fallback_command.clear();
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
    assert!(out.contains("Agents") && out.contains("State") && !out.contains("native"), "{out}");
    // One letter for each agent, in a place of its own.
    let row = |title: &str| out.lines().find(|line| line.contains(title)).unwrap().to_owned();
    assert!(row("Fix the pelican bug").contains("bug  ") && row("Fix the pelican bug").contains(" C      "), "{out}");
    assert!(row("Write docs").contains(" C X     "), "{out}");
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
fn enter_on_mixed_session_asks_for_the_agent() {
    let mut f = fx();
    let cwd = f.dir.path();
    let native_id = "01a1f4d8-109c-7973-9e6f-a2409f8b6982";
    let rollout = cwd.join(format!("rollout-2026-12-11T10-00-00-{native_id}.jsonl"));
    std::fs::write(&rollout, "").unwrap();
    let store = &f.app.ctx.store;
    let last = seg(store, AgentKind::Codex, native_id, rollout.to_str().unwrap(), cwd.to_str().unwrap(),
        "Continued docs", vec![item("1", ItemKind::Assistant, "docs are done", false)]);
    store.attach_segment(&last, &f.mixed_sid).unwrap();
    f.app.ctx.cfg.agents.claude.binary = "/bin/false".into();
    f.app.ctx.cfg.agents.codex.binary = "/bin/true".into();
    f.app.reload();
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.mixed_sid).unwrap();
    f.app.open_detail(&f.mixed_sid, None);
    let shown = render(&mut f.app, 120, 30);
    assert!(shown.contains("continue docs"), "{shown}");
    f.app.on_key(code(KeyCode::Esc));
    // `o` starts no agent; Enter asks which one opens it.
    f.app.on_key(ch('o'));
    assert!(f.app.dialog.is_none() && f.app.pending.is_none());
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.mixed_sid).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&f.app.dialog, Some(Dialog::Open(d)) if d.session.as_deref() == Some(f.mixed_sid.as_str())));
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
    assert!(out.contains("m-1") && out.contains("Prompts"), "segments: {out}");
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
    st.upsert_side_questions(AgentKind::Codex, "x1", None, &[qa("s#1", 3_000, "what is 2+2? answer FOUR-SIDE", Some("FOUR-SIDE"))]).unwrap();
    st.upsert_side_questions(AgentKind::Codex, "x1", None, &[qa("s#2", 7_000, "still there?", None)]).unwrap();
    // Claude keeps no answer; without a time the question follows the last turn.
    let none = SideQa { key: "a1@0".into(), asked_at: None, question: "claude side question".into(), answer: None };
    st.upsert_side_questions(AgentKind::Claude, "a1", None, &[none]).unwrap();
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
fn search_opens_the_session_and_tab_its_detail() {
    let mut f = fx();
    f.app.on_key(ch('/'));
    type_str(&mut f.app, "docs");
    let out = render(&mut f.app, 100, 12);
    assert!(out.contains("/ docs"), "{out}");
    let s = f.app.search.as_ref().unwrap();
    assert!(!s.hits.is_empty());
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&f.app.dialog, Some(Dialog::Open(d)) if d.session.as_deref() == Some(f.mixed_sid.as_str())));
    f.app.on_key(code(KeyCode::Esc));
    assert!(f.app.pending.is_none() && f.app.dialog.is_none() && f.app.search.is_some());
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
        author: None,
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
    assert!(out.contains("the transcripts stay untouched"), "{out}");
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
    let file = f.app.ctx.paths.agent_root(AgentKind::Claude).join("projects/w/a1.jsonl");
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
    assert!(out.contains("Keys") && out.contains("enter opens, tab shows details"), "{out}");
    assert!(out.contains("Open session"), "{out}");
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
    // Agents, then Folder (A to Z), then Prompts (largest first).
    f.app.on_key(ch('s'));
    assert_eq!(f.app.sort, Sort { col: SortCol::Agent, desc: false });
    assert_eq!(titles(&f.app), vec!["Fix the pelican bug", "Write docs"]);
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
        assert!(footer.contains("enter Open") && footer.contains("q Quit") && !footer.contains("?"), "width {w}: {footer}");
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
        assert!(!out.contains("Tokens") && !out.contains("d Delete") && out.contains("Agents"), "{out}");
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
    let want = ["Session ▲", "Agents ▲", "Folder ▲", "▼ Turns", "▼ Tokens", "Last active ▼"];
    for (i, w) in want.iter().enumerate() {
        f.app.on_key(ch('s'));
        let h = header(&mut f.app, 120);
        assert!(h.contains(w), "column {i}: {h}");
        // The other names stay whole.
        for name in ["Session", "Agents", "Folder", "Turns", "Tokens", "Last active"] {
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
fn settings_show_remaining_tabs_and_config() {
    let mut f = fx();
    f.app.on_key(ch(','));
    let out = render(&mut f.app, 120, 30);
    assert!(
        out.contains("Instructions") && out.contains("Memory") && out.contains("Workspaces")
            && out.contains("Keys") && out.contains("Config") && out.contains("AGENTS.md"),
        "{out}"
    );
    assert!(
        !out.contains("Skills") && !out.contains("Subagents") && !out.contains("Plugins") && !out.contains("MCP"),
        "removed tabs must not appear:\n{out}"
    );
    // Navigate to Config tab and verify config.toml is shown and mouse toggle works.
    loop {
        if matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Config) {
            break;
        }
        f.app.on_key(code(KeyCode::Right));
    }
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("config.toml") && !out.contains("mcp.toml"), "{out}");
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
    let home = f.app.ctx.paths.agent_root(AgentKind::Codex);
    std::fs::create_dir_all(home).unwrap();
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
    app.on_key(code(KeyCode::Right));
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
fn every_agent_of_the_usage_has_a_number() {
    let mut f = fx();
    f.app.ctx.cfg.frag.agents = AgentKind::ALL.map(|agent| agent.as_str().into()).to_vec();
    f.app.on_key(ch('u'));
    f.app.on_key(ch('5'));
    let out = render(&mut f.app, 120, 30);
    assert!(matches!(&f.app.dialog, Some(Dialog::Usage(u)) if u.tab == UsageTab::all(&f.app.ctx.cfg)[4]) && out.contains("1-5"), "{out}");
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

    // Conflict with 'a' (Archive) is rejected.
    f.app.on_key(ch('a'));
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
    join_as(app, name, "server", "alice");
}

/// The workspace is joined at this server as this account.
fn join_as(app: &App, name: &str, server: &str, actor: &str) {
    crate::workspace::test_identity(&app.ctx.paths, name, server, actor);
    crate::sync::refresh_here(&app.ctx.store, &app.ctx.paths, &app.ctx.cfg).unwrap();
}

fn seed_remote_session_cache(
    store: &Store,
    ws: &str,
    id: &str,
    title: &str,
    shared_by: &str,
    turns: Vec<crate::workspace::RemoteSessionTurn>,
) {
    let row = crate::store::SharedSessionCacheRow {
        id: id.into(),
        workspace: ws.into(),
        title: title.into(),
        summary: format!("Summary of {title}"),
        topics_json: "[\"rust\"]".into(),
        shared_by: shared_by.into(),
        agent: "codex".into(),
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
    let original_cfg = "# keep intact\n[workspaces]\n";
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
    let ws_sid = f.app.ctx.store.create_session_in("Team local task", "/work/team", "frag", "frag-team", "ro").unwrap();
    f.app.ctx.store.attach_segment(&ws_local_seg, &ws_sid).unwrap();
    seed_remote_session_cache(
        &f.app.ctx.store,
        "frag-team",
        "snap-remote-1",
        "Teammate shared session",
        "alice",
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
    assert_eq!(f.app.sessions.len(), 2);
    assert_eq!(f.app.counts[0], 2);
    let personal_out = render(&mut f.app, 120, 24);
    assert!(personal_out.contains("[Personal]") && personal_out.contains("[frag-team]"), "{personal_out}");
    assert!(!personal_out.contains("Team local task") && !personal_out.contains("Teammate shared session"), "{personal_out}");

    // 'w' cycles to frag-team: the teammate's session beside the local one; Active badge counts both (2).
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");
    assert_eq!(f.app.list_rows.len(), 2);
    assert_eq!(f.app.counts[0], 2);
    let team_out = render(&mut f.app, 120, 24);
    assert!(team_out.contains("Team local task") && team_out.contains("Teammate shared session"), "{team_out}");
    assert!(team_out.contains("@alice") && team_out.contains("STATE") && !team_out.contains("LOCK"), "{team_out}");
    assert!(!team_out.contains("Fix the pelican bug"), "{team_out}");

    // 'w' cycles back to personal; config.toml on disk was never mutated.
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "personal");
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), original_cfg);
}

#[test]
fn workspace_search_isolates_to_active_workspace() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");

    // Add obsidian match in personal and in frag-team (local and a teammate's).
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
    let w_sid = f.app.ctx.store.create_session_in("Team obsidian local", "/work/team", "frag", "frag-team", "ro").unwrap();
    f.app.ctx.store.attach_segment(&w_seg, &w_sid).unwrap();

    seed_remote_session_cache(
        &f.app.ctx.store,
        "frag-team",
        "snap-obs-remote",
        "Remote obsidian thread",
        "bob",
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

    // Switch to frag-team and search: excludes personal, includes both local team + [remote] hit.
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
    let s1 = f.app.ctx.store.create_session_in("Blocked team session", "/work/team", "frag", "frag-team", "ro").unwrap();
    f.app.ctx.store.attach_segment(&s1_seg, &s1).unwrap();
    crate::sync::share(&f.app.ctx.store, &s1, "frag-team").unwrap();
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
    let s2 = f.app.ctx.store.create_session_in("Downgrade team session", "/work/team", "frag", "frag-team", "ro").unwrap();
    f.app.ctx.store.attach_segment(&s2_seg, &s2).unwrap();
    crate::sync::share(&f.app.ctx.store, &s2, "frag-team").unwrap();
    f.app.ctx.store.set_session_sync_status(&s2, "secret_blocked").unwrap();

    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "frag-team");
    let pos1 = f.app.list_rows.iter().position(|r| matches!(r, ListRow::Local(session) if session.id == s1)).unwrap();
    f.app.sel = pos1;

    let list_out = render(&mut f.app, 120, 24);
    assert!(list_out.contains("not shared: secret") && list_out.contains("p Recover"), "{list_out}");

    f.app.on_key(ch('p'));
    assert!(matches!(
        &f.app.dialog,
        Some(Dialog::ShareSession(ShareSessionForm { kind: ShareSessionMode::Recovery { .. }, .. }))
    ));
    let rec_out = render(&mut f.app, 100, 24);
    assert!(rec_out.contains("Enable redact-on-push") && rec_out.contains("Downgrade session to private"), "{rec_out}");

    // Option 0: Enable redact-on-push & retry sync.
    f.app.on_key(code(KeyCode::Enter));
    close_share_notice(&mut f.app);
    let row1 = f.app.ctx.store.session(&s1).unwrap();
    assert!(row1.redact_on_push);
    assert_eq!(row1.sync_status, "");

    // Option 1 on s2: Downgrade to private.
    let pos2 = f.app.list_rows.iter().position(|r| matches!(r, ListRow::Local(session) if session.id == s2)).unwrap();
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
    let wish: String = f.app.ctx.store.conn.query_row("SELECT want FROM outbox WHERE key=?1", [&s2], |r| r.get(0)).unwrap();
    assert_eq!(wish, "removed");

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
    assert!(share_out.contains("Gate 1 BLOCKED") && share_out.contains("Workspace") && share_out.contains("Redact") && !share_out.contains("Mode"), "{share_out}");
    assert!(!share_out.contains("sk-ant-api03"), "{share_out}");
    f.app.on_key(ch('x'));
    let redacted_out = render(&mut f.app, 100, 24);
    assert!(redacted_out.contains("REDACTED"), "{redacted_out}");
}

#[test]
fn teammate_session_opens_offline() {
    let (mut f, _, folder) = login_flow();
    // Nobody listens there: a call would fail.
    add_remote_ws(&mut f.app, "frag-team", "http://127.0.0.1:9", "rw");
    let turn = |role: &str, text: &str| crate::workspace::RemoteSessionTurn { role: role.into(), text: text.into(), ts: None };
    seed_remote_session_cache(&f.app.ctx.store, "frag-team", "snap-1", "Shared runbook", "alice",
        vec![turn("user", "how to deploy"), turn("assistant", "run systemctl restart")]);
    f.app.cwd = folder.to_string_lossy().into_owned();
    f.app.on_key(ch('w'));
    f.app.on_key(code(KeyCode::Enter));
    let dialog = render(&mut f.app, 120, 30);
    for text in ["Open \"Shared runbook\"", "by alice", "Folder", "Claude", "Codex", "new · gets a handoff"] {
        assert!(dialog.contains(text), "misses {text}:\n{dialog}");
    }
    for (w, h) in [(160, 8), (60, 16), (50, 30)] {
        assert!(render(&mut f.app, w, h).contains("gets a handoff"), "{w}x{h}");
    }
    f.app.on_key(code(KeyCode::Enter));
    let plan = planned(&f.app).clone();
    let (ctx, sid) = (&f.app.ctx, plan.session.clone().unwrap());
    assert!(ctx.store.session(&sid).is_err(), "a plan stores nothing");
    crate::open::start(&ctx.paths, &ctx.store, &ctx.cfg, &plan, (24, 80), |_, cwd| {
        // The agent asks for it as soon as it runs.
        let text = crate::handoff::build(&ctx.store, plan.link.as_deref().unwrap(), &crate::memory::privacy::Scrubber::new(&[]), 24 * 1024).unwrap().text;
        for part in ["> continues Shared runbook by alice\n", "\n> how to deploy\n", "\n> run systemctl restart\n"] {
            assert!(text.contains(part), "misses {part}:\n{text}");
        }
        Ok(crate::running::tests::info("h1", Some(&sid), plan.agent, cwd))
    }).unwrap();

    f.app.pending = None;
    f.app.reload();
    assert_eq!(f.app.list_rows.len(), 2, "the teammate's stays in the list");
    f.app.open_detail(&sid, None);
    let detail = render(&mut f.app, 120, 40);
    for text in ["continues Shared runbook by alice", "how to deploy"] {
        assert!(detail.contains(text), "misses {text}:\n{detail}");
    }
}

#[test]
fn a_session_frag_has_no_copy_of_does_not_open() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "http://127.0.0.1:9", "rw");
    seed_remote_session_cache(&f.app.ctx.store, "frag-team", "snap-1", "Only listed", "alice", vec![]);
    f.app.on_key(ch('w'));
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.dialog.is_none());
    assert!(f.app.msg.as_ref().is_some_and(|m| m.err && m.text.contains("no copy of this session yet")));
}

#[test]
fn private_is_offered_only_in_a_teams_folder() {
    let (mut f, _, folder) = login_flow();
    add_remote_ws(&mut f.app, "frag-team", "http://127.0.0.1:9", "rw");
    f.app.ctx.cfg.workspaces.remote[0].projects = vec!["app".into()];
    let meta = crate::workspace::WorkspaceRuntimeMeta { joined_at: Some(1), server_id: Some("server".into()), actor: Some("alice".into()), ..Default::default() };
    crate::workspace::save_workspace_state(&f.app.ctx.paths, "frag-team", meta).unwrap();
    let elsewhere = f.dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();

    f.app.cwd = elsewhere.to_string_lossy().into_owned();
    f.app.on_key(ch('n'));
    let out = render(&mut f.app, 120, 30);
    assert!(!out.contains("frag-team reads") && !out.contains("private"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    assert!(!planned(&f.app).private);
    f.app.pending = None;

    f.app.cwd = folder.to_string_lossy().into_owned();
    f.app.on_key(ch('n'));
    for (w, h) in [(120, 30), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("The team frag-team reads this") && out.contains("private"), "{w}x{h}:\n{out}");
    }
    to_field(&mut f.app, super::open_dialog::Focus::Team);
    f.app.on_key(code(KeyCode::Right));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Private: stays on this machine"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    assert!(planned(&f.app).private);
    f.app.pending = None;

    // A new folder in the project is the team's too, and the dialog says so before it makes it.
    f.app.on_key(ch('n'));
    f.app.on_key(code(KeyCode::Up));
    type_str(&mut f.app, &format!("{}/later", folder.display()));
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("new folder") && out.contains("The team frag-team reads this session") && !folder.join("later").exists(), "{out}");
    f.app.on_key(code(KeyCode::Esc));

    // Outside git a folder counts by its own name, also before it is there.
    f.app.ctx.cfg.workspaces.remote[0].projects = vec!["api".into(), "elsewhere".into()];
    for (name, reads) in [("api", true), ("other", false)] {
        f.app.on_key(ch('n'));
        f.app.on_key(code(KeyCode::Up));
        type_str(&mut f.app, &format!("{}/{name}", elsewhere.display()));
        f.app.on_key(code(KeyCode::Enter));
        let out = render(&mut f.app, 120, 30);
        assert!(out.contains("new folder") && out.contains("The team frag-team reads") == reads, "{name}: {out}");
        f.app.on_key(code(KeyCode::Esc));
    }
}

#[test]
fn preview_of_a_teammates_session_is_read_only_and_opens() {
    let (mut f, _, _) = login_flow();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "ro");
    seed_remote_session_cache(&f.app.ctx.store, "frag-team", "snap-1", "Shared runbook", "alice", vec![
        crate::workspace::RemoteSessionTurn { role: "user".into(), text: "how to deploy".into(), ts: None },
        crate::workspace::RemoteSessionTurn { role: "assistant".into(), text: "run systemctl restart".into(), ts: None },
    ]);
    f.app.on_key(ch('w'));
    f.app.on_key(ch('v'));
    let detail = render(&mut f.app, 120, 30);
    for text in ["how to deploy", "run systemctl restart", "@alice", "enter continues it as your own session", "enter Open"] {
        assert!(detail.contains(text), "misses {text}:\n{detail}");
    }
    assert!(!detail.contains("Fork") && !detail.contains("Lock"), "{detail}");
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&f.app.dialog, Some(Dialog::Open(d)) if d.handoff && d.session.is_none()));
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
    seed_remote_session_cache(&f.app.ctx.store, "frag-team", "snap-ws-1", "Team sprint", "alice", vec![]);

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
    let s1 = f.app.ctx.store.create_session_in("Secret blocked local", "/work/team", "frag", "frag-team", "ro").unwrap();
    f.app.ctx.store.attach_segment(&s1_seg, &s1).unwrap();
    f.app.ctx.store.set_session_sync_status(&s1, "secret_blocked").unwrap();
    seed_remote_session_cache(
        &f.app.ctx.store,
        "frag-team",
        "snap-sz-1",
        "Remote locked thread",
        "alice",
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
    // The share dialog renders cleanly at all 4 sizes too.

    f.app.sel = f.app.list_rows.iter().position(|r| matches!(r, ListRow::Local(_))).unwrap();
    f.app.on_key(ch('p'));
    for (w, h) in [(160u16, 8u16), (120, 30), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("Secret detected"), "{w}x{h}:\n{out}");
    }
    f.app.on_key(code(KeyCode::Esc));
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
fn interface_never_waits_for_the_network() {
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
    use std::time::{Duration, Instant};

    let asked = Arc::new(AtomicBool::new(false));
    let saw_request = asked.clone();
    let srv = TestMockServer::spawn(move |_, _, _| {
        saw_request.store(true, Ordering::Release);
        std::thread::sleep(Duration::from_millis(1300));
        (500, "{}".into())
    });
    let url = format!("http://{}", srv.addr);
    let mut f = fx();
    let paths = f.app.ctx.paths.clone();
    // The thread has its own connection: it needs a database on disk.
    f.app.ctx.store = Store::open(&paths.db).unwrap();
    let turns = vec![item("1", ItemKind::User, "slow server", true)];
    let segment = seg(&f.app.ctx.store, AgentKind::Claude, "s1", "/nonexistent/s1.jsonl", "/work/alpha", "Slow share", turns);
    f.app.ctx.store.ensure_session_for_segment(&segment).unwrap();
    add_remote_ws(&mut f.app, "frag-team", &url, "rw");
    crate::config::save_remote_workspace(&paths, &f.app.ctx.cfg.workspaces.remote[0]).unwrap();
    crate::config::save_workspace_token(&paths, "frag-team", "frag_ws_testtoken1234567890").unwrap();
    f.app.reload();
    f.app.start_sync();
    let waiting = Instant::now();
    while !asked.load(Ordering::Acquire) {
        assert!(waiting.elapsed() < Duration::from_secs(10), "the sync never asked the server");
        std::thread::sleep(Duration::from_millis(5));
    }

    let start = std::time::Instant::now();
    f.app.on_key(ch('p'));
    f.app.on_key(code(KeyCode::Enter));
    f.app.tick();
    let out = render(&mut f.app, 120, 24);
    assert!(start.elapsed() < std::time::Duration::from_secs(1), "{:?}", start.elapsed());
    assert!(out.contains("uploading in the background"), "{out}");
    // The session is the team's now, and the list still draws while the server is silent.
    close_share_notice(&mut f.app);
    f.app.on_key(ch('w'));
    let list = render(&mut f.app, 120, 24);
    assert!(start.elapsed() < std::time::Duration::from_secs(1), "{:?}", start.elapsed());
    assert!(list.contains("Slow share"), "{list}");

    let start = Instant::now();
    f.app.on_key(ch('R'));
    render(&mut f.app, 120, 24);
    let list_refresh = start.elapsed();

    f.app.on_key(ch(','));
    let mut settings_refresh = Vec::new();
    for tab in [crate::settings::Tab::Memory, crate::settings::Tab::Workspaces] {
        while !matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.tab == tab) {
            f.app.on_key(code(KeyCode::Right));
        }
        let start = Instant::now();
        f.app.on_key(ch('R'));
        render(&mut f.app, 120, 24);
        settings_refresh.push((tab, start.elapsed()));
    }
    assert!(list_refresh < Duration::from_secs(1), "list R blocked for {list_refresh:?}");
    for (tab, elapsed) in settings_refresh {
        assert!(elapsed < Duration::from_secs(1), "{tab:?} R blocked for {elapsed:?}");
    }
}

#[test]
fn memory_publish_reports_server_error_without_blocking_redraw() {
    use std::time::{Duration, Instant};

    let mut f = fx_on_disk(true);
    seed_memory_notes(&f);
    let srv = TestMockServer::spawn(|method, path, _| {
        if path == "/admin/api/workspaces" { return (200, r#"{"server_id":"server"}"#.into()); }
        assert_eq!((method, path), ("POST", "/v1/workspaces/frag-team/notes"));
        std::thread::sleep(Duration::from_millis(1300));
        (500, r#"{"error":"server down"}"#.into())
    });
    let paths = f.app.ctx.paths.clone();
    add_remote_ws(&mut f.app, "frag-team", &format!("http://{}", srv.addr), "rw");
    crate::config::save_remote_workspace(&paths, &f.app.ctx.cfg.workspaces.remote[0]).unwrap();
    crate::config::save_workspace_token(&paths, "frag-team", "frag_ws_testtoken1234567890").unwrap();
    open_memory_tab(&mut f.app);
    f.app.on_key(ch('S'));
    assert!(matches!(f.app.dialog, Some(Dialog::Publish(_))));

    let start = Instant::now();
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 120, 24);
    assert!(start.elapsed() < Duration::from_secs(1), "Enter blocked for {:?}", start.elapsed());
    assert!(out.contains("publishing note"), "{out}");
    while !matches!(&f.app.dialog, Some(Dialog::Publish(form)) if form.error.as_ref().is_some_and(|e| e.contains("server down"))) {
        assert!(start.elapsed() < Duration::from_secs(10), "publish failure never arrived");
        f.app.tick();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_sync(app: &mut App, summary: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        app.tick();
        if app.msg.as_ref().is_some_and(|m| m.text.contains(summary) && !m.err) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "waiting for {summary:?}, last message: {:?}", app.msg.as_ref().map(|m| &m.text));
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn workspace_sync_and_share_submit_round_trip() {
    use serde_json::json;

    let mut f = fx_on_disk(true);
    let srv = TestMockServer::spawn(move |method, path, body| {
        if method == "GET" && path == "/admin/api/workspaces" {
            (200, json!({"server_id":"server","workspaces":[{"id":"frag-team","secret_policy":"strict","auto_publish":"live","extra_patterns":[]}]}).to_string())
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
                "id": "snap-1",
                "workspace_id": "frag-team",
                "title": "Remote thread",
                "summary": "Summary",
                "topics": [],
                "shared_by": "bob",
                "agent": "codex",
                "version": 2,
                "turn_count": 1,
                "tools_included": false,
                "created_at": "2026-12-09T10:00:00Z",
                "updated_at": "2026-12-09T10:00:00Z"
            }]}).to_string())
        } else if method == "GET" && path == "/v1/workspaces/frag-team/sessions/snap-1" {
            (200, json!({
                "id": "snap-1",
                "workspace_id": "frag-team",
                "title": "Remote thread",
                "summary": "Summary",
                "topics": [],
                "shared_by": "bob",
                "agent": "codex",
                "version": 2,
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
        } else if method == "PUT" && path.starts_with("/v1/workspaces/frag-team/sessions/by-source/") {
            let upload: serde_json::Value = serde_json::from_str(body).unwrap();
            let turns = upload["turns"].as_array().unwrap().len();
            (200, json!({"id": "snap-new-1", "version": 1, "turns": turns, "server_id": "server"}).to_string())
        } else {
            (404, "{}".into())
        }
    });

    let ws_url = format!("http://{}", srv.addr);
    add_remote_ws(&mut f.app, "frag-team", &ws_url, "rw");
    f.app.ctx.cfg.workspaces.remote[0].auto_sync_mins = 0;
    crate::config::save_remote_workspace(&f.app.ctx.paths, &f.app.ctx.cfg.workspaces.remote[0]).unwrap();
    crate::config::save_workspace_token(&f.app.ctx.paths, "frag-team", "frag_ws_testtoken1234567890").unwrap();
    let state = crate::workspace::WorkspaceRuntimeMeta { server_id: Some("server".into()), actor: Some("alice".into()), ..Default::default() };
    crate::workspace::save_workspace_state(&f.app.ctx.paths, "frag-team", state).unwrap();

    // 1. Settings -> Workspaces tab -> 'R' syncs workspace and updates counts + toast.
    f.app.on_key(ch(','));
    loop {
        if matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Workspaces) {
            break;
        }
        f.app.on_key(code(KeyCode::Right));
    }
    f.app.on_key(ch('R'));
    wait_for_sync(&mut f.app, "synced frag-team: 1 note(s), 1 session(s)");
    f.app.on_key(code(KeyCode::Esc));

    // 2. Share a personal session via 'p' -> Share mode -> Enter moves it to frag-team and queues it.
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.on_key(ch('p'));
    f.app.on_key(code(KeyCode::Enter));
    close_share_notice(&mut f.app);
    let shared_row = f.app.ctx.store.session(&f.claude_sid).unwrap();
    assert_eq!(shared_row.workspace, "frag-team");
    assert_eq!(shared_row.share_mode, "ro");

    f.app.on_key(ch('w'));
    // 3. Main list workspace sync via refresh_with_workspace_sync flashes summary.
    f.app.refresh_with_workspace_sync();
    wait_for_sync(&mut f.app, "synced frag-team:");
    assert_eq!(f.app.ctx.store.session(&f.claude_sid).unwrap().remote_snap_id.as_deref(), Some("snap-new-1"));
}

#[test]
fn search_tab_on_a_teammates_session_shows_it_and_esc_returns() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "http://127.0.0.1:9", "rw");
    let long_reply = (1..=25).map(|i| format!("line {i} from remote reply")).collect::<Vec<_>>().join("\n");
    seed_remote_session_cache(
        &f.app.ctx.store,
        "frag-team",
        "snap-ro-detail",
        "Remote RO detail test",
        "alice",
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

    // Open search, query "remote", press Tab on the hit.
    f.app.on_key(ch('/'));
    for c in "remote".chars() {
        f.app.on_key(ch(c));
    }
    assert!(f.app.search.as_ref().is_some_and(|s| !s.hits.is_empty()));
    f.app.on_key(code(KeyCode::Tab));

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

    // `Esc` from Detail returns cleanly to Search with query preserved.
    f.app.on_key(code(KeyCode::Esc));
    assert!(matches!(f.app.screen, Screen::List));
    assert!(f.app.search.as_ref().is_some_and(|s| s.query.text() == "remote"));
    assert!(f.app.search_back.is_none());
}

#[test]
fn remote_workspace_sort_skips_hidden_columns() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "http://127.0.0.1:9", "rw");
    seed_remote_session_cache(
        &f.app.ctx.store,
        "frag-team",
        "snap-rw-unlocked",
        "Open rw thread",
        "alice",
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
}

#[test]
fn pick_scopes_targets_to_active_workspace() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "http://127.0.0.1:9", "rw");

    // Create two local sessions in frag-team (each with a segment) alongside personal sessions from fx().
    let t1 = f.app.ctx.store.create_session_in("Team One", "/w", "frag", "frag-team", "ro").unwrap();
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

    let t2 = f.app.ctx.store.create_session_in("Team Two", "/w", "frag", "frag-team", "ro").unwrap();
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
        .position(|r| matches!(r, ListRow::Local(session) if session.id == t1))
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
    let s1 = f.app.ctx.store.create_session_in("Blocked Gate1", "/w", "frag", "frag-team", "ro").unwrap();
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
    let s2 = f.app.ctx.store.create_session_in("Blocked Gate2", "/w", "frag", "frag-team", "ro").unwrap();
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
        .position(|r| matches!(r, ListRow::Local(session) if session.id == s1))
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
        .position(|r| matches!(r, ListRow::Local(session) if session.id == s2))
        .unwrap();
    f.app.on_key(ch('p'));
    let screen2 = render(&mut f.app, 100, 24);
    assert!(screen2.contains("Gate 2"), "missing Gate 2 fallback in Recovery modal:\n{screen2}");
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
    assert!(personal_out.lines().any(|line| line.contains("Fix the pelican bug  open ")), "{personal_out}");

    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none(), "must not open already-open Personal session");
    assert!(
        f.app.msg.as_ref().is_some_and(|m| m.text.contains("already open in another frag window")),
        "{:?}",
        f.app.msg.as_ref().map(|m| m.text.as_str())
    );

    // 2. Workspace session open in another window.
    let w_sid = f.mixed_sid.clone();
    f.app.ctx.store.set_session_workspace(&w_sid, "frag-team", "ro").unwrap();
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
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&f.app.dialog, Some(Dialog::Open(d)) if d.session.as_deref() == Some(p_sid.as_str())));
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
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while fx.app.ctx.cfg.agents.agy.default_model != "agy-model" {
        assert!(std::time::Instant::now() < end, "the label was not resolved");
        fx.app.tick_live(crate::model::now_ms());
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(fx.app.ctx.cfg.agents.agy.default_effort, "high");
    // In the list a known id asks for nothing, an unknown label asks once.
    let models = || fake.calls.lock().unwrap().iter().filter(|call| **call == ("models", AgentKind::Agy)).count();
    fx.app.dialog = None;
    fx.app.tick_live(crate::model::now_ms());
    assert_eq!(models(), 1);
    Ok(())
}

#[test]
fn usage_quota_retries_after_backoff() -> anyhow::Result<()> {
    let mut fx = fx();
    let quotas = live_fixture(&mut fx);
    let files = |fx: &Fx| -> Vec<_> { std::fs::read_dir(&fx.app.ctx.paths.data_dir).unwrap().flatten().map(|e| e.file_name()).collect() };
    let before = files(&fx);
    let t0 = crate::model::now_ms();
    // The list shows no quota: nothing is asked.
    settle_live(&mut fx.app, t0);
    assert!(quotas.calls.lock().unwrap().is_empty());
    quotas.set(AgentKind::Claude, Err("rate limited (429)"));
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
fn suspend_respects_custom_bindings_and_key_capture() {
    let mut fx = fx();
    let key = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert!(super::should_suspend(&fx.app, key));
    fx.app.ctx.cfg.keys.refresh = "ctrl+z".into();
    assert!(!super::should_suspend(&fx.app, key));
    fx.app.ctx.cfg.keys = Default::default();
    fx.app.on_key(ch(','));
    let Some(Dialog::Settings(st)) = &mut fx.app.dialog else { panic!() };
    st.capturing_key = Some(crate::config::KeyAction::Refresh);
    assert!(!super::should_suspend(&fx.app, key));
}

fn mouse_at(app: &mut App, kind: crossterm::event::MouseEventKind, at: (u16, u16)) {
    app.on_mouse(crossterm::event::MouseEvent { kind, column: at.0, row: at.1, modifiers: KeyModifiers::NONE });
}

fn open_form(app: &App) -> &super::open_dialog::OpenForm {
    let Some(Dialog::Open(form)) = &app.dialog else { panic!("no dialog") };
    form
}

/// Who opens the session in the dialog now.
fn opener(app: &App) -> &str {
    let form = open_form(app);
    form.rows.get(form.sel).map_or(if form.on_solo() { "Solo" } else { "Crew" }, |row| row.agent.name())
}

/// Goes to a field of the dialog with the arrows.
fn to_field(app: &mut App, field: super::open_dialog::Focus) {
    for key in [KeyCode::Up, KeyCode::Down] {
        for _ in 0..8 {
            if open_form(app).focus == field { return; }
            // The list of folders keeps the arrows for itself.
            if open_form(app).focus == super::open_dialog::Focus::Folder { app.on_key(code(KeyCode::Esc)); }
            app.on_key(code(key));
        }
    }
    panic!("no field {field:?}: {}", render(app, 120, 30));
}

/// Chooses who opens it, as a user does.
fn open_in(app: &mut App, who: &str) {
    to_field(app, super::open_dialog::Focus::Agent);
    for _ in 0..6 {
        if opener(app) == who { return; }
        app.on_key(code(KeyCode::Right));
    }
    panic!("nobody called {who}: {}", render(app, 120, 30));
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
    let at = locate(app, "Usage");
    mouse_at(app, Down(Left), at);
    render(app, 50, 16);
    mouse_at(app, Up(Left), at);
    assert!(app.dialog.is_none());
    let at = locate(app, "Usage");
    click(app, at);
    render(app, 120, 30);
    click(app, (0, 0));
    assert!(matches!(&app.dialog, Some(Dialog::Usage(_))));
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
    assert!(matches!(&app.dialog, Some(Dialog::Open(d)) if d.session.as_deref() == Some(fx.claude_sid.as_str())));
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
    assert!(matches!(&app.dialog, Some(Dialog::Settings(s)) if s.tab == crate::settings::Tab::Memory));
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
fn selection_does_not_activate_controls_or_edit_inputs() {
    use crossterm::event::{MouseButton::Left, MouseEventKind::*};
    let mut fx = fx();
    let app = &mut fx.app;
    let button = locate(app, "Usage");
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
fn selection_detail_and_help() {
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
    let title = "Example title that must be cropped before the column that names its state";
    let sid = app.ctx.store.create_session_in(title, "/work/team", "frag", "frag-team", "ro").unwrap();
    app.ctx.store.set_session_sync_status(&sid, "secret_blocked").unwrap();
    app.workspace = "frag-team".into();
    app.reload();
    let at = locate(app, "Example");
    let badge = locate(app, "not shared: secret");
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
fn short_help_keeps_exit_hint_without_mouse() {
    let mut f = fx();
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

#[test]
fn detail_enter_opens_the_dialog_and_preserves_scroll() {
    let mut f = fx();
    f.app.on_key(ch('v'));
    let _ = render(&mut f.app, 80, 12);
    if let Screen::Detail(d) = &mut f.app.screen {
        d.scroll = 3;
    }
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(f.app.dialog, Some(Dialog::Open(_))));
    f.app.on_key(code(KeyCode::Esc));
    let Screen::Detail(d) = &f.app.screen else { panic!("expected Detail") };
    assert_eq!(d.scroll, 3);
}

#[test]
fn an_open_detail_shows_what_was_written_since() {
    let mut f = fx();
    f.app.on_key(ch('v'));
    let _ = render(&mut f.app, 100, 30);
    let Screen::Detail(d) = &f.app.screen else { panic!("expected Detail") };
    let (sid, before) = (d.session.id.clone(), d.items.len());
    let conn = &f.app.ctx.store.conn;
    conn.execute("INSERT INTO items(segment_id, ord, source_ref, kind, text, chars, turn) SELECT segment_id, MAX(ord)+1, 'later', 'assistant', 'written meanwhile', 17, MAX(turn)
        FROM items WHERE segment_id=(SELECT id FROM segments WHERE session_id=?1 ORDER BY position DESC LIMIT 1)", [&sid]).unwrap();
    f.app.ctx.store.touch_session(&sid).unwrap();
    f.app.reload();
    let Screen::Detail(d) = &f.app.screen else { panic!("expected Detail") };
    assert_eq!(d.items.len(), before + 1);
}

#[test]
fn what_works_is_not_archived() {
    let (mut f, sid, folder) = crewed();
    crew_host(&mut f, &sid, &folder);
    f.app.reload();
    select(&mut f.app, &sid);
    let status = |f: &Fx| f.app.ctx.store.session(&sid).unwrap().status;
    for state in [db::State::Works, db::State::NeedsYou] {
        crew_does(&mut f.app, &sid, state);
        f.app.on_key(ch('a'));
        assert_eq!(status(&f), "active", "{state:?}");
        assert!(render(&mut f.app, 120, 30).contains("stop it first"));
    }
    crew_does(&mut f.app, &sid, db::State::Idle);
    f.app.on_key(ch('a'));
    assert_eq!(status(&f), "archived");
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("“build it” is archived"), "{out}");
}

#[test]
fn a_started_session_is_brought_in_sight() {
    let mut f = fx();
    let id = f.app.sessions[0].id.clone();
    let agent = f.app.sessions[0].chain[0];
    f.app.filter = Filter::Agent(AgentKind::ALL.into_iter().find(|a| *a != agent && !f.app.sessions[0].chain.contains(a)).unwrap());
    f.app.view = View::Archived;
    f.app.reload();
    assert!(f.app.sessions.iter().all(|s| s.id != id));
    f.app.bring_in_sight(&id);
    assert!(f.app.view == View::Active && f.app.filter == Filter::All);
    assert_eq!(f.app.selected().unwrap().id, id);
    // What is nowhere changes nothing.
    f.app.view = View::Hidden;
    f.app.reload();
    f.app.bring_in_sight("nobody");
    assert!(f.app.view == View::Hidden);
}

// ---------- setup ----------

/// Homes of Claude and Codex with little in them, one shared skill.
fn setup_homes(f: &Fx) {
    let home = f.dir.path();
    for (rel, text) in [
        (".claude/settings.json", "{\n  \"theme\": \"dark\"\n}\n"),
        (".codex/config.toml", "model = \"gpt-6\"\n"),
        (".agents/AGENTS.md", "# Rules\n"),
        (".agents/skills/review/SKILL.md", "review\n"),
    ] {
        std::fs::create_dir_all(home.join(rel).parent().unwrap()).unwrap();
        std::fs::write(home.join(rel), text).unwrap();
    }
}

#[test]
fn setup_dialog_on_the_first_start_shows_everything_and_writes_after_y() {
    let mut f = fx();
    f.app.offer_setup();
    assert!(f.app.dialog.is_none(), "no agent was ever started: nothing to ask");
    setup_homes(&f);
    f.app.offer_setup();
    assert!(matches!(f.app.dialog, Some(Dialog::Setup(_))));
    for (w, h) in [(120, 30), (60, 16)] {
        f.app.on_key(ch('g'));
        let mut seen = String::new();
        let mut last = String::new();
        loop {
            let out = render(&mut f.app, w, h);
            assert!(out.contains("Set up frag") && out.contains("y Write") && out.contains("esc Not now"), "{w}x{h}: {out}");
            if out == last { break; }
            seen.push_str(&out);
            last = out;
            f.app.on_key(ch('j'));
        }
        for line in ["~/.claude.json (new)", "+   \"mcpServers\": {", "mcp__frag__history_show", "~/.codex/config.toml",
            "+ [mcp_servers.frag]", "~/.claude/skills/review ->", "Codex does not read the shared rules"] {
            assert!(seen.contains(line), "{w}x{h}: {line:?} in {seen}");
        }
        assert!(!seen.contains("\"theme\""), "unchanged lines are not shown");
    }
    // enter opens sessions in the list, so it does not count as a yes here.
    f.app.on_key(code(KeyCode::Enter));
    assert!(!f.dir.path().join(".claude.json").exists());
    f.app.on_key(ch('y'));
    assert!(f.app.dialog.is_none());
    assert!(f.app.msg.as_ref().is_some_and(|m| !m.err && m.text.contains("frag is set up")));
    let paths = &f.app.ctx.paths;
    assert!(crate::setup::registered(paths, AgentKind::Claude) && crate::setup::registered(paths, AgentKind::Codex));
}

#[test]
fn setup_dialog_is_offered_once_and_esc_writes_nothing() {
    let mut f = fx();
    setup_homes(&f);
    f.app.offer_setup();
    f.app.on_key(code(KeyCode::Esc));
    assert!(f.app.dialog.is_none());
    f.app.offer_setup();
    assert!(f.app.dialog.is_none(), "asked once");
    assert!(!f.dir.path().join(".claude.json").exists() && !f.app.ctx.paths.state_dir.join("setup.json").exists());

    // Settings still leads there, and back.
    f.app.on_key(ch(','));
    f.app.on_key(code(KeyCode::Left));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Set up") && out.contains("not in Claude, Codex"), "{out}");
    f.app.on_key(ch('j'));
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(f.app.dialog, Some(Dialog::Setup(_))));
    f.app.on_key(code(KeyCode::Esc));
    assert!(matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Config && st.sel == 1));
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(ch('y'));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("in Claude, Codex") && !out.contains("not in"), "{out}");
}

#[test]
fn setup_dialog_shows_the_new_plan_when_a_file_changed_meanwhile() {
    let mut f = fx();
    setup_homes(&f);
    let settings = f.dir.path().join(".claude/settings.json");
    f.app.offer_setup();
    std::fs::write(&settings, "{\n  \"theme\": \"light\"\n}\n").unwrap();
    f.app.on_key(ch('y'));
    for (w, h) in [(120, 30), (60, 16)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("meanwhile") && out.contains("y Write"), "{w}x{h}: {out}");
    }
    assert!(!f.dir.path().join(".claude.json").exists());
    f.app.on_key(ch('y'));
    assert!(f.app.dialog.is_none(), "{}", render(&mut f.app, 120, 30));
    let text = std::fs::read_to_string(settings).unwrap();
    assert!(text.contains("light") && text.contains("mcp__frag__memory_read"), "{text}");
}

fn open_crew_tab(app: &mut App) {
    app.on_key(ch(','));
    while !matches!(&app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Crew) {
        app.on_key(code(KeyCode::Right));
    }
}

fn select_row(app: &mut App, name: &str) {
    let Some(Dialog::Settings(st)) = &mut app.dialog else { panic!("expected settings") };
    st.sel = st.entries.iter().position(|e| e.name.trim() == name).unwrap();
}

/// Ticks until the catalog the open form asked for has arrived.
fn catalog(app: &mut App, agent: AgentKind) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut now = 1_800_000_000_000;
    while matches!(app.live.models(agent), crate::live::State::Loading) {
        assert!(std::time::Instant::now() < end, "no catalog");
        app.tick_live(now);
        now += 1;
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

fn saved_crew(app: &App) -> crate::crew::def::CrewDef {
    crate::crew::def::CrewDef::load(&Config::load(&app.ctx.paths).unwrap(), "default").unwrap()
}

#[test]
fn settings_crew_tab_lists_crews_and_changes_the_mode() {
    use crate::crew::def::Mode;
    let mut f = fx();
    open_crew_tab(&mut f.app);
    let out = render(&mut f.app, 120, 30);
    for text in ["default", "mode auto", "coordinator", "planner", "executor", "tester", "reviewer", "after changes"] {
        assert!(out.contains(text), "{text}:\n{out}");
    }
    f.app.on_key(ch('m'));
    assert_eq!(saved_crew(&f.app).mode, Mode::Plan);
    // Bypass is only set after a yes; 'n' goes on to the next mode.
    f.app.on_key(ch('m'));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Bypass"), "{out}");
    assert_eq!(saved_crew(&f.app).mode, Mode::Plan);
    f.app.on_key(code(KeyCode::Esc));
    assert_eq!(saved_crew(&f.app).mode, Mode::Plan);
    assert!(matches!(f.app.dialog, Some(Dialog::Settings(_))));
    f.app.on_key(ch('m'));
    f.app.on_key(ch('y'));
    assert_eq!(saved_crew(&f.app).mode, Mode::Bypass);
    f.app.on_key(ch('m'));
    assert_eq!(saved_crew(&f.app).mode, Mode::Ask);
    for (w, h) in [(60, 16), (160, 8), (50, 30)] {
        render(&mut f.app, w, h);
    }
}

#[test]
fn the_built_in_crew_is_saved_with_its_own_agents() {
    let mut f = crew_fx("[frag]\nagents = [\"claude\"]\n");
    let agents = |app: &App| crate::crew::def::CrewDef::load_for(&Config::load(&app.ctx.paths).unwrap(), "default", &[]).unwrap().roles.into_values().map(|role| role.agent).collect::<Vec<_>>();
    let own: Vec<_> = crate::crew::def::CrewDef::built_in().roles.into_values().map(|role| role.agent).collect();
    // Its job is another one: who stands in for Codex was not chosen.
    select_row(&mut f.app, "executor");
    f.app.on_key(code(KeyCode::Enter));
    while settings_form(&f.app).role.as_ref().unwrap().field != crate::tui::role_form::Field::Job { f.app.on_key(code(KeyCode::Down)); }
    type_str(&mut f.app, " Fast.");
    f.app.on_key(code(KeyCode::Enter));
    assert!(settings_form(&f.app).role.is_none(), "{}", render(&mut f.app, 120, 30));
    assert!(saved_crew(&f.app).roles["executor"].job.ends_with(" Fast."));
    assert_eq!(agents(&f.app), own);
    // A form of a crew that is saved shows its own agent, also one that is turned off.
    select_row(&mut f.app, "default");
    f.app.on_key(ch('m'));
    assert_eq!((agents(&f.app), saved_crew(&f.app).mode), (own, crate::crew::def::Mode::Plan));
}

#[test]
fn crew_role_form_takes_models_and_efforts_from_the_agent() {
    use crate::live::{ModelInfo, tests::Fake};
    let mut f = fx();
    let fake = std::sync::Arc::new(Fake::default());
    fake.catalogs.lock().unwrap().insert(AgentKind::Codex, vec![
        ModelInfo { id: "gpt-a".into(), efforts: vec!["low".into(), "high".into()], default: true, ..Default::default() },
        ModelInfo { id: "gpt-b".into(), efforts: vec!["medium".into()], ..Default::default() },
    ]);
    f.app.live = crate::live::Live::with(fake);
    open_crew_tab(&mut f.app);
    select_row(&mut f.app, "executor");
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Model") && out.contains("loading"), "{out}");
    catalog(&mut f.app, AgentKind::Codex);
    // Model, then the efforts of that model.
    f.app.on_key(code(KeyCode::Down));
    assert!(render(&mut f.app, 120, 30).contains("gpt-a"), "the default has its name");
    f.app.on_key(code(KeyCode::Right));
    f.app.on_key(code(KeyCode::Down));
    f.app.on_key(code(KeyCode::Right));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("gpt-b") && out.contains("medium"), "{out}");
    // The job is typed; 'q' and ',' are text there, and a paste lands there.
    for _ in 0..8 {
        f.app.on_key(code(KeyCode::Down));
    }
    f.app.on_key(ch('q'));
    f.app.on_key(ch(','));
    f.app.on_paste(" now");
    for (w, h) in [(60, 16), (160, 8), (50, 30)] {
        render(&mut f.app, w, h);
    }
    f.app.on_key(code(KeyCode::Enter));
    let role = saved_crew(&f.app).roles["executor"].clone();
    assert_eq!((role.model.as_str(), role.effort.as_str()), ("gpt-b", "medium"));
    assert!(role.job.ends_with("q, now"), "{}", role.job);
    assert!(matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.role.is_none()));
}

#[test]
fn crew_role_form_shows_unavailable_and_refuses_an_invalid_role() {
    use crate::live::tests::Fake;
    let mut f = fx();
    let fake = std::sync::Arc::new(Fake::default());
    *fake.models.lock().unwrap() = Some("not signed in".into());
    f.app.live = crate::live::Live::with(fake);
    open_crew_tab(&mut f.app);
    select_row(&mut f.app, "tester");
    f.app.on_key(code(KeyCode::Enter));
    catalog(&mut f.app, AgentKind::Claude);
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("unavailable"), "{out}");
    // Access 'write' on a role that runs after changes is refused and nothing is written.
    for _ in 0..3 {
        f.app.on_key(code(KeyCode::Down));
    }
    f.app.on_key(code(KeyCode::Right));
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("after_changes"), "{out}");
    assert!(!f.app.ctx.paths.config_dir.join("config.toml").exists());
    f.app.on_key(code(KeyCode::Esc));
    assert!(matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.role.is_none()));
}

#[test]
fn a_broken_crew_is_shown_and_the_old_table_is_announced() {
    let f = fx();
    let Fx { app, dir, .. } = f;
    let paths = app.ctx.paths.clone();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::write(paths.config_dir.join("config.toml"), "[crew]\n[crews.default]\nmode = \"fast\"\n").unwrap();
    let ctx = Ctx { cfg: Config::load(&paths).unwrap(), paths, store: Store::open_in_memory().unwrap() };
    let mut app = App::with_cwd(ctx, "/work".into());
    assert!(app.msg.as_ref().is_some_and(|m| m.text.contains("[crew]")));
    open_crew_tab(&mut app);
    let out = render(&mut app, 120, 30);
    assert!(out.contains("fast"), "{out}");
    app.on_key(ch('m'));
    assert!(app.msg.as_ref().is_some_and(|m| m.err));
    drop(dir);
}

const COMMENTED: &str = "# mine\n[frag]\nagents = [\"claude\", \"codex\"] # two\n\n[crews.default]\nmode = \"ask\" # careful\n\n[crews.default.roles.coordinator]\nagent = \"claude\"\n\n# checks\n[crews.default.roles.tester]\nagent = \"claude\"\naccess = \"tests\"\nrun = \"after_changes\"\n\n# last\n[trash]\npurge_after_days = 7\n";

fn crew_fx(text: &str) -> Fx {
    let mut f = fx();
    std::fs::create_dir_all(&f.app.ctx.paths.config_dir).unwrap();
    std::fs::write(config_file(&f.app), text).unwrap();
    f.app.ctx.cfg = Config::load(&f.app.ctx.paths).unwrap();
    open_crew_tab(&mut f.app);
    f
}

fn config_file(app: &App) -> std::path::PathBuf {
    app.ctx.paths.config_dir.join("config.toml")
}

fn config_text(app: &App) -> String {
    std::fs::read_to_string(config_file(app)).unwrap()
}

fn kept(text: &str) {
    for part in ["# mine", "# two", "# last", "[trash]", "purge_after_days = 7"] {
        assert!(text.contains(part), "{part}:\n{text}");
    }
}

fn settings_form(app: &App) -> &SettingsForm {
    match &app.dialog {
        Some(Dialog::Settings(st)) => st,
        _ => panic!("expected settings"),
    }
}

#[test]
fn crew_tab_adds_a_role_with_defaults() {
    use crate::crew::def::{Access, RunRule};
    let mut f = crew_fx(COMMENTED);
    f.app.on_key(ch('n'));
    type_str(&mut f.app, "Docs");
    let out = render(&mut f.app, 60, 16);
    assert!(out.contains("a-z, 0-9"), "{out}");
    assert!(out.contains("enter Create") && !out.contains("esc Close"), "{out}");
    // Not accepted, and 'q' and 'x' are only letters here.
    f.app.on_key(code(KeyCode::Enter));
    assert!(settings_form(&f.app).role.is_none());
    for _ in 0..4 {
        f.app.on_key(code(KeyCode::Backspace));
    }
    type_str(&mut f.app, "tester");
    let out = render(&mut f.app, 60, 16);
    assert!(out.contains("exists"), "{out}");
    for _ in 0..6 {
        f.app.on_key(code(KeyCode::Backspace));
    }
    type_str(&mut f.app, "qx-docs");
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("qx-docs") && out.contains("Codex") && out.contains("on request"), "{out}");
    assert_eq!(config_text(&f.app), COMMENTED, "nothing is written before the form is saved");
    f.app.on_key(code(KeyCode::Enter));
    let role = saved_crew(&f.app).roles["qx-docs"].clone();
    assert_eq!((role.agent, role.access, role.run), (AgentKind::Codex, Access::Read, RunRule::OnRequest));
    kept(&config_text(&f.app));
    let st = settings_form(&f.app);
    assert_eq!(st.entries[st.sel].name.trim(), "qx-docs");
}

#[test]
fn crew_tab_copies_a_crew_under_a_new_name() {
    let mut f = crew_fx(COMMENTED);
    f.app.on_key(ch('c'));
    type_str(&mut f.app, "default");
    f.app.on_key(code(KeyCode::Enter));
    assert!(settings_form(&f.app).name.is_some());
    for _ in 0..7 {
        f.app.on_key(code(KeyCode::Backspace));
    }
    f.app.on_paste("fast");
    f.app.on_key(code(KeyCode::Enter));
    let cfg = Config::load(&f.app.ctx.paths).unwrap();
    let load = |name| crate::crew::def::CrewDef::load(&cfg, name).unwrap();
    assert_eq!(load("fast"), load("default"));
    kept(&config_text(&f.app));
    let st = settings_form(&f.app);
    assert_eq!(st.entries[st.sel].name, "fast");
}

#[test]
fn crew_tab_removes_roles_and_crews_after_a_yes() {
    let more = "\n[crews.fast.roles.coordinator]\nagent = \"codex\"\n";
    let mut f = crew_fx(&format!("{COMMENTED}{more}"));
    let before = config_text(&f.app);
    select_row(&mut f.app, "coordinator");
    let out = render(&mut f.app, 60, 16);
    assert!(!out.contains("x Remove"), "{out}");
    f.app.on_key(ch('x'));
    assert!(settings_form(&f.app).ask.is_none() && f.app.msg.as_ref().is_some_and(|m| m.err));
    select_row(&mut f.app, "tester");
    let out = render(&mut f.app, 60, 16);
    assert!(out.contains("x Remove") && out.contains("enter Edit"), "{out}");
    f.app.on_key(ch('x'));
    let out = render(&mut f.app, 60, 16);
    assert!(out.contains("Remove role tester"), "{out}");
    f.app.on_key(code(KeyCode::Esc));
    assert_eq!(config_text(&f.app), before);
    f.app.on_key(ch('x'));
    f.app.on_key(ch('y'));
    assert!(!saved_crew(&f.app).roles.contains_key("tester"));
    kept(&config_text(&f.app));

    select_row(&mut f.app, "fast");
    let out = render(&mut f.app, 60, 16);
    for hint in ["m Mode", "n Role", "c Copy", "x Remove", "esc Close"] {
        assert!(out.contains(hint), "{hint}:\n{out}");
    }
    f.app.on_key(ch('x'));
    f.app.on_key(ch('y'));
    assert!(!config_text(&f.app).contains("fast"));

    select_row(&mut f.app, "default");
    f.app.on_key(ch('x'));
    let out = render(&mut f.app, 60, 16);
    assert!(out.contains("built-in"), "{out}");
    f.app.on_key(ch('y'));
    assert!(f.app.msg.as_ref().is_some_and(|m| m.text.contains("built-in")));
    assert!(!config_text(&f.app).contains("crews"), "{}", config_text(&f.app));
    kept(&config_text(&f.app));
    // Nothing is left to remove.
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("planner") && !out.contains("x Remove"), "{out}");
    f.app.on_key(ch('x'));
    assert!(settings_form(&f.app).ask.is_none());
}

#[test]
fn crew_form_does_not_overwrite_a_change_on_disk() {
    let mut f = crew_fx(COMMENTED);
    select_row(&mut f.app, "tester");
    f.app.on_key(code(KeyCode::Enter));
    let changed = COMMENTED.replace("access = \"tests\"", "access = \"tests\"\njob = \"by hand\"");
    std::fs::write(config_file(&f.app), &changed).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    assert!(settings_form(&f.app).role.as_ref().is_some_and(|form| form.error.as_ref().is_some_and(|e| e.contains("changed"))));
    assert_eq!(config_text(&f.app), changed);
    // A change elsewhere is kept, and the save goes through.
    f.app.on_key(code(KeyCode::Esc));
    f.app.on_key(ch('m'));
    select_row(&mut f.app, "tester");
    f.app.on_key(code(KeyCode::Enter));
    let other = config_text(&f.app).replace("purge_after_days = 7", "purge_after_days = 9");
    std::fs::write(config_file(&f.app), &other).unwrap();
    f.app.on_key(code(KeyCode::Down));
    f.app.on_key(code(KeyCode::Right));
    f.app.on_key(code(KeyCode::Enter));
    assert!(settings_form(&f.app).role.is_none());
    assert!(config_text(&f.app).contains("purge_after_days = 9"));
}

#[test]
fn crew_job_is_edited_as_text_of_its_own() {
    let job = "Checks the change. ".repeat(12);
    let text = format!("[crews.default.roles.coordinator]\nagent = \"claude\"\n[crews.default.roles.writer]\nagent = \"codex\"\njob = \"{}\"\n", job.trim());
    let mut f = crew_fx(&text);
    select_row(&mut f.app, "writer");
    f.app.on_key(code(KeyCode::Enter));
    for _ in 0..8 {
        f.app.on_key(code(KeyCode::Down));
    }
    let out = render(&mut f.app, 60, 16);
    assert!(out.matches("the change.").count() >= 3 && out.contains("alt+enter Newline"), "{out}");
    let alt = |code| KeyEvent::new(code, KeyModifiers::ALT);
    f.app.on_key(alt(KeyCode::Enter));
    type_str(&mut f.app, "Last line.");
    // Up stays in the text while there is a line above.
    f.app.on_key(code(KeyCode::Up));
    f.app.on_key(code(KeyCode::Home));
    type_str(&mut f.app, ">");
    for _ in 0..40 {
        f.app.on_key(code(KeyCode::Down));
    }
    f.app.on_key(code(KeyCode::End));
    f.app.on_paste("\r\nPasted.");
    for (w, h) in [(160, 8), (50, 30), (20, 6)] {
        render(&mut f.app, w, h);
    }
    f.app.on_key(code(KeyCode::Enter));
    let saved = saved_crew(&f.app).roles["writer"].job.clone();
    assert!(saved.contains(">Checks") && saved.ends_with("\nLast line.\nPasted."), "{saved}");
}

#[test]
fn crew_form_without_agents_keeps_the_agent() {
    let mut f = crew_fx(&COMMENTED.replace("[\"claude\", \"codex\"]", "[]"));
    select_row(&mut f.app, "tester");
    f.app.on_key(code(KeyCode::Enter));
    for key in [KeyCode::Left, KeyCode::Right, KeyCode::Char(' ')] {
        f.app.on_key(code(key));
    }
    assert_eq!(settings_form(&f.app).role.as_ref().unwrap().agent(), AgentKind::Claude);
}

#[test]
fn settings_tabs_wait_for_the_answer_of_the_crew_tab() {
    use crate::settings::Tab;
    let mut f = crew_fx(COMMENTED);
    for key in ['x', 'n'] {
        select_row(&mut f.app, "default");
        f.app.on_key(ch(key));
        let at = locate(&mut f.app, "Memory");
        click(&mut f.app, at);
        let st = settings_form(&f.app);
        assert!(st.tab == Tab::Crew && (st.ask.is_some() || st.name.is_some()), "{key}");
        // Another tab never shows the question.
        let Some(Dialog::Settings(st)) = &mut f.app.dialog else { panic!() };
        st.reload(&f.app.ctx);
        assert!(st.ask.is_none() && st.name.is_none(), "{key}");
    }
    let at = locate(&mut f.app, "Memory");
    click(&mut f.app, at);
    assert!(settings_form(&f.app).tab == Tab::Memory);
    assert_eq!(config_text(&f.app), COMMENTED);
}

#[test]
fn crew_tab_reads_the_file_before_it_acts() {
    use crate::crew::def::Mode;
    let mut f = crew_fx(COMMENTED);
    let write = |f: &Fx, text: &str| std::fs::write(config_file(&f.app), text).unwrap();
    // The next mode comes after the one on disk.
    write(&f, &COMMENTED.replace("\"ask\"", "\"auto\""));
    f.app.on_key(ch('m'));
    assert_eq!(saved_crew(&f.app).mode, Mode::Plan);
    // A form opens with the role as the file has it, also when a role before it is new.
    select_row(&mut f.app, "tester");
    let more = COMMENTED.replace("access = \"tests\"", "access = \"tests\"\njob = \"by hand\"");
    let more = format!("{more}\n[crews.default.roles.docs]\nagent = \"codex\"\n");
    write(&f, &more);
    f.app.on_key(code(KeyCode::Enter));
    let st = settings_form(&f.app);
    assert_eq!(st.entries[st.sel].name.trim(), "tester");
    assert_eq!(st.role.as_ref().unwrap().original.as_ref().unwrap().job, "by hand");
    // The role is gone: the save is refused, and so is its row after esc.
    let none = COMMENTED.replace("[crews.default.roles.tester]", "[crews.other.roles.coordinator]")
        .replace("access = \"tests\"\nrun = \"after_changes\"\n", "");
    write(&f, &none);
    f.app.on_key(code(KeyCode::Enter));
    assert!(settings_form(&f.app).role.as_ref().unwrap().error.is_some());
    f.app.on_key(code(KeyCode::Esc));
    let st = settings_form(&f.app);
    assert!(st.role.is_none() && !st.entries.iter().any(|e| e.name.trim() == "tester"));
    // Gone before the form opens: said, not ignored.
    write(&f, COMMENTED);
    f.app.reload_config().unwrap();
    let Some(Dialog::Settings(st)) = &mut f.app.dialog else { panic!() };
    st.reload(&f.app.ctx);
    select_row(&mut f.app, "tester");
    write(&f, &none);
    f.app.on_key(code(KeyCode::Enter));
    assert!(settings_form(&f.app).role.is_none() && f.app.msg.as_ref().is_some_and(|m| m.err && m.text.contains("tester")));
}

#[test]
fn crew_form_ignores_keys_with_modifiers() {
    let mut f = crew_fx(COMMENTED);
    select_row(&mut f.app, "tester");
    f.app.on_key(code(KeyCode::Enter));
    let role = |f: &Fx| settings_form(&f.app).role.as_ref().map(|form| (form.field, form.result()));
    let before = role(&f);
    for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
        for key in [KeyCode::Left, KeyCode::Right, KeyCode::Char(' '), KeyCode::Enter, KeyCode::Down] {
            f.app.on_key(KeyEvent::new(key, modifiers));
            assert_eq!(role(&f), before, "{modifiers} {key}");
        }
    }
    f.app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    assert_eq!(role(&f), before);
    for _ in 0..8 {
        f.app.on_key(code(KeyCode::Down));
    }
    type_str(&mut f.app, "One.");
    f.app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    type_str(&mut f.app, "Two.");
    f.app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
    type_str(&mut f.app, "Three.");
    assert_eq!(config_text(&f.app), COMMENTED);
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(saved_crew(&f.app).roles["tester"].job, "One.\nTwo.\nThree.");
}

#[test]
fn a_reopened_role_form_asks_again_after_a_failure() {
    use crate::live::{Live, State, tests::Fake};
    let mut f = crew_fx(COMMENTED);
    let fake = std::sync::Arc::new(Fake::default());
    *fake.models.lock().unwrap() = Some("not signed in".into());
    f.app.live = Live::with(fake.clone());
    select_row(&mut f.app, "tester");
    f.app.on_key(code(KeyCode::Enter));
    catalog(&mut f.app, AgentKind::Claude);
    assert!(matches!(f.app.live.models(AgentKind::Claude), State::Unavailable(_)));
    *fake.models.lock().unwrap() = None;
    f.app.on_key(code(KeyCode::Esc));
    f.app.on_key(code(KeyCode::Enter));
    catalog(&mut f.app, AgentKind::Claude);
    assert!(matches!(f.app.live.models(AgentKind::Claude), State::Ready(..)));
    // A catalog that is there is not asked for again.
    let asked = fake.calls.lock().unwrap().len();
    f.app.on_key(code(KeyCode::Esc));
    f.app.on_key(code(KeyCode::Enter));
    f.app.tick_live(1_800_000_000_100);
    assert_eq!(fake.calls.lock().unwrap().len(), asked);
}

#[test]
fn the_hints_of_bypass_say_what_its_keys_do() {
    let mut f = crew_fx(&COMMENTED.replace("\"ask\"", "\"plan\""));
    f.app.on_key(ch('m'));
    let out = render(&mut f.app, 60, 16);
    assert!(out.contains("y Set") && out.contains("n Next") && out.contains("esc Stay") && !out.contains("esc No"), "{out}");
}

fn close_share_notice(app: &mut App) {
    assert!(matches!(&app.dialog, Some(Dialog::ShareNotice(_))));
    app.on_key(code(KeyCode::Enter));
    assert!(app.dialog.is_none());
}

/// A session of "frag-team" with one exchange, as the list shows it.
fn team_session(app: &mut App, id: &str, title: &str, share_mode: &str) -> String {
    let segment = seg(&app.ctx.store, AgentKind::Claude, id, &format!("/nonexistent/{id}.jsonl"), "/work/team", title,
        vec![item("1", ItemKind::User, "hello", true), item("2", ItemKind::Assistant, "hi", false)]);
    let sid = app.ctx.store.create_session_in(title, "/work/team", "frag", "frag-team", share_mode).unwrap();
    app.ctx.store.attach_segment(&segment, &sid).unwrap();
    sid
}

fn select_team_row(app: &mut App, sid: &str) {
    app.sel = app.list_rows.iter().position(|r| matches!(r, ListRow::Local(session) if session.id == sid)).unwrap();
}

fn wish(app: &App, sid: &str) -> String {
    app.ctx.store.conn.query_row("SELECT want FROM outbox WHERE key=?1", [sid], |r| r.get(0)).unwrap()
}

/// Search finds what the list does not show, and another frag can take its session away.
#[test]
fn details_never_act_on_another_session() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");
    let shared = team_session(&mut f.app, "s1", "Shared task", "ro");
    let other = team_session(&mut f.app, "s2", "Other task", "private");
    f.app.on_key(ch('w'));
    for key in ['p', 'e'] {
        f.app.filter = Filter::All;
        f.app.reload();
        f.app.open_detail(&other, None);
        // The list only has the shared one.
        f.app.filter = Filter::Agent(AgentKind::Codex);
        f.app.reload();
        f.app.select_session(&shared);
        // Still there: it is the one that is meant.
        f.app.on_key(ch(key));
        let sid = match &f.app.dialog {
            Some(Dialog::ShareSession(form)) => form.sid.clone(),
            Some(Dialog::Rename(form)) => form.sid.clone(),
            _ => panic!("no dialog for {key}"),
        };
        assert_eq!(sid, other);
        f.app.on_key(code(KeyCode::Esc));
        f.app.reload();
        f.app.select_session(&shared);
        f.app.ctx.store.conn.execute_batch("PRAGMA foreign_keys=OFF; SAVEPOINT gone").unwrap();
        f.app.ctx.store.conn.execute("DELETE FROM sessions WHERE id=?1", [&other]).unwrap();
        f.app.on_key(ch(key));
        assert!(f.app.dialog.is_none() && matches!(f.app.screen, Screen::List), "{key}");
        assert!(f.app.msg.as_ref().unwrap().err, "{key}");
        assert_eq!(f.app.ctx.store.session(&shared).unwrap().share_mode, "ro");
        f.app.ctx.store.conn.execute_batch("ROLLBACK TO gone; RELEASE gone").unwrap();
    }
}

#[test]
fn w5_share_dialog_refuses_a_rejoined_destination() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");
    let sid = team_session(&mut f.app, "w5", "Earlier task", "private");
    f.app.on_key(ch('w'));
    select_team_row(&mut f.app, &sid);
    f.app.on_key(ch('p'));
    assert!(matches!(&f.app.dialog, Some(Dialog::ShareSession(_))));
    join_as(&f.app, "frag-team", "second", "alice");
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(f.app.ctx.store.session(&sid).unwrap().share_mode, "private");
}

#[test]
fn w5_share_dialog_names_the_move_and_destination() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "ops", "https://hub.example.com", "rw");
    let sid = team_session(&mut f.app, "w5-move", "Earlier task", "private");
    // Select the session directly so the workspace filter cannot hide it.
    f.app.workspace = "frag-team".into();
    f.app.reload();
    select_team_row(&mut f.app, &sid);
    f.app.on_key(ch('p'));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("moves it from frag-team to ops") && out.contains("alice at"), "{out}");
}

#[test]
fn share_key_makes_a_session_private_and_shares_it_again() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");
    let sid = team_session(&mut f.app, "t1", "Team task", "ro");
    crate::sync::share(&f.app.ctx.store, &sid, "frag-team").unwrap();
    f.app.on_key(ch('w'));
    select_team_row(&mut f.app, &sid);
    for (w, h) in [(120, 30), (60, 16)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("team") && out.contains("p Private"), "{out}");
    }

    f.app.on_key(ch('p'));
    assert!(f.app.dialog.is_none());
    assert_eq!(f.app.ctx.store.session(&sid).unwrap().share_mode, "private");
    assert_eq!(wish(&f.app, &sid), "removed");
    assert!(render(&mut f.app, 60, 16).contains("private"));

    // Sharing it again asks first.
    f.app.on_key(ch('p'));
    assert!(matches!(&f.app.dialog, Some(Dialog::ShareSession(_))));
    assert_eq!(wish(&f.app, &sid), "removed");
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(f.app.ctx.store.session(&sid).unwrap().share_mode, "ro");
    assert_eq!(wish(&f.app, &sid), "shared");
}

#[test]
fn a_session_shared_with_another_server_says_so_and_p_shares_it() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");
    let sid = team_session(&mut f.app, "t2", "Earlier task", "ro");
    crate::sync::share(&f.app.ctx.store, &sid, "frag-team").unwrap();
    join_as(&f.app, "frag-team", "another", "alice");
    f.app.on_key(ch('w'));
    select_team_row(&mut f.app, &sid);
    for (w, h) in [(120, 30), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("not shared here"), "{out}");
    }
    f.app.on_key(ch('v'));
    let out = render(&mut f.app, 60, 16);
    assert!(out.contains("not shared here · was for another server or account · p") && out.contains("p Share"), "{out}");
    f.app.on_key(ch('p'));
    assert!(matches!(&f.app.dialog, Some(Dialog::ShareSession(_))));
    f.app.on_key(code(KeyCode::Enter));
    close_share_notice(&mut f.app);
    assert_eq!(f.app.ctx.store.session(&sid).unwrap().sync_status, "");
    let out = render(&mut f.app, 60, 16);
    assert!(out.contains("team · frag-team"), "{out}");
}

#[test]
fn detail_names_withdrawals_from_previous_workspace() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");
    let sid = team_session(&mut f.app, "t2", "Moved session", "private");
    f.app.ctx.store.conn.execute(
        "INSERT INTO outbox (workspace,server,actor,url,key,want,rev,sent_json)
         VALUES ('ops','previous','bob','https://old',?1,'removed',2,json_object('rev',1))", [&sid],
    ).unwrap();
    f.app.on_key(ch('w'));
    select_team_row(&mut f.app, &sid);
    f.app.on_key(ch('v'));
    for (w, h) in [(120, 30), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("1 pending") && out.contains("ops") && out.contains("bob") && out.contains("previous"), "{out}");
        assert!(!out.contains("stays on this machine"));
    }
}

#[test]
fn list_and_detail_name_the_state_and_the_reason() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");
    let blocked = team_session(&mut f.app, "t2", "Blocked task", "ro");
    crate::sync::share(&f.app.ctx.store, &blocked, "frag-team").unwrap();
    f.app.ctx.store.set_session_sync_status(&blocked, "secret_blocked").unwrap();
    f.app.ctx.store.conn.execute("UPDATE outbox SET last_error='turn 1: github_token (line 1)'", []).unwrap();
    f.app.on_key(ch('w'));
    select_team_row(&mut f.app, &blocked);
    for (w, h) in [(120, 30), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("not shared: secret"), "{out}");
    }
    f.app.on_key(ch('v'));
    for (w, h) in [(120, 30), (60, 16)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("not shared: secret") && out.contains("github_token"), "{out}");
    }

    // The key works in the detail view too: recovery, then private.
    f.app.on_key(ch('p'));
    f.app.on_key(code(KeyCode::Down));
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 60, 16);
    assert!(matches!(f.app.screen, Screen::Detail(_)) && out.contains("private · this session stays"), "{out}");
    f.app.on_key(ch('p'));
    f.app.on_key(code(KeyCode::Enter));
    close_share_notice(&mut f.app);
    let out = render(&mut f.app, 60, 16);
    assert!(out.contains("team · frag-team"), "{out}");
    f.app.on_key(ch('p'));
    assert!(render(&mut f.app, 60, 16).contains("private · this session stays"));
}

#[test]
fn first_shared_session_of_a_workspace_is_explained_once() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");
    f.app.refresh();
    assert!(f.app.dialog.is_none());
    let sid = team_session(&mut f.app, "t3", "Team task", "ro");
    crate::sync::share(&f.app.ctx.store, &sid, "frag-team").unwrap();
    f.app.refresh();
    for (w, h) in [(120, 30), (60, 16)] {
        let out = render(&mut f.app, w, h);
        for part in ["frag-team", "without tool output", "private", "enter"] {
            assert!(out.contains(part), "{part}: {out}");
        }
    }
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.dialog.is_none());
    f.app.refresh();
    assert!(f.app.dialog.is_none());
    assert!(crate::workspace::share_notice_seen(&f.app.ctx.paths, "frag-team"));
}

// ---------- open dialog ----------

/// A session "login flow" in a real folder: Agy worked first, Claude last; frag is set up.
fn login_flow() -> (Fx, String, std::path::PathBuf) {
    let mut f = fx();
    let folder = f.dir.path().join("app");
    std::fs::create_dir_all(&folder).unwrap();
    let mut git = std::process::Command::new("git");
    crate::git::clear_git_env(&mut git);
    assert!(git.args(["init", "-q", "-b", "master"]).arg(&folder).status().unwrap().success());
    for agent in AgentKind::ALL {
        std::fs::create_dir_all(f.app.ctx.paths.agent_root(agent)).unwrap();
    }
    let plan = crate::setup::plan(&f.app.ctx.paths, &AgentKind::ALL, false).unwrap();
    crate::setup::apply(&f.app.ctx.paths, &plan).unwrap();
    let st = &f.app.ctx.store;
    let native = |agent: AgentKind, id: &str, at: i64, turns: usize| {
        let file = crate::homes::transcript_folders(&f.app.ctx.paths, agent)[0].join(id);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "").unwrap();
        let meta = SegmentMeta { title: Some("login flow".into()), last_activity_at: Some(at), ..Default::default() };
        let segment = st.upsert_segment(&SegmentUpsert {
            agent, native_id: id, transcript_path: &file.to_string_lossy(), cwd: &folder.to_string_lossy(), meta: &meta,
        }).unwrap();
        let items: Vec<ParsedItem> = (0..turns).map(|n| item(&n.to_string(), ItemKind::User, "go on", true)).collect();
        st.insert_items(&segment, &items).unwrap();
        st.refresh_segment_stats(&segment).unwrap();
        segment
    };
    let now = crate::model::now_ms();
    f.app.ctx.cfg.frag.agents = AgentKind::ALL.map(|a| a.as_str().to_string()).to_vec();
    let agy = native(AgentKind::Agy, "019f0000-0000-7000-8000-0000000000a1", now - 3 * 86_400_000, 1);
    let claude = native(AgentKind::Claude, "019f0000-0000-7000-8000-0000000000c1", now - 3_600_000, 2);
    let sid = st.ensure_session_for_segment(&agy).unwrap();
    st.attach_segment(&claude, &sid).unwrap();
    f.app.reload();
    f.app.sel = f.app.sessions.iter().position(|s| s.id == sid).unwrap();
    (f, sid, folder)
}

fn planned(app: &App) -> &crate::open::OpenPlan {
    match &app.pending {
        Some(Pending::Open(plan)) => plan,
        other => panic!("no plan: {other:?}, {:?}", app.dialog.is_some()),
    }
}

/// Writes to the native files of Claude and Codex, in the folder of the project.
fn native_turn(paths: &Paths, agent: AgentKind, id: &str, folder: &std::path::Path, asked: &str, answer: &str) {
    use std::io::Write;
    let at = chrono::Utc::now().to_rfc3339();
    let (file, lines) = match agent {
        AgentKind::Claude => (format!("projects/w/{id}.jsonl"), vec![
            serde_json::json!({"type":"user","uuid":uuid::Uuid::new_v4().to_string(),"timestamp":at,"cwd":folder,"message":{"role":"user","content":asked}}),
            serde_json::json!({"type":"assistant","uuid":uuid::Uuid::new_v4().to_string(),"timestamp":at,"cwd":folder,
                "message":{"role":"assistant","content":[{"type":"text","text":answer}],"stop_reason":"end_turn"}}),
        ]),
        _ => (format!("sessions/2026/12/22/rollout-2026-12-22T10-00-00-{id}.jsonl"), vec![
            serde_json::json!({"timestamp":at,"type":"session_meta","payload":{"id":id,"cwd":folder,"source":"cli"}}),
            serde_json::json!({"timestamp":at,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":asked}]}}),
            serde_json::json!({"timestamp":at,"type":"event_msg","payload":{"type":"user_message","message":asked}}),
            serde_json::json!({"timestamp":at,"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":answer}]}}),
        ]),
    };
    let file = paths.agent_root(agent).join(file);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(file).unwrap();
    for line in lines { writeln!(file, "{line}").unwrap(); }
}

/// The user left Claude in its window and changes to Codex: nothing told frag that Claude went on.
#[test]
fn what_an_agent_did_since_is_in_the_handoff_and_in_the_news() {
    const CLAUDE: &str = "0190b000-0000-7000-8000-0000000000c1";
    const CODEX: &str = "0190b000-0000-7000-8000-0000000000d1";
    let mut f = fx_on_disk(true);
    let paths = f.app.ctx.paths.clone();
    let folder = f.dir.path().join("app");
    std::fs::create_dir_all(&folder).unwrap();
    for agent in AgentKind::ALL { std::fs::create_dir_all(paths.agent_root(agent)).unwrap(); }
    let plan = crate::setup::plan(&paths, &AgentKind::ALL, false).unwrap();
    crate::setup::apply(&paths, &plan).unwrap();
    f.app.ctx.cfg.frag.agents = AgentKind::ALL.map(|a| a.as_str().to_string()).to_vec();
    let handoff = |f: &Fx| {
        let plan = planned(&f.app);
        let native = match &plan.kind { crate::open::OpenKind::Continue { native_id, .. } => native_id.as_str(), _ => CODEX };
        let sid = plan.session.as_deref().unwrap();
        let link = crate::open::link_native(&f.app.ctx.store, sid, plan.agent, native, matches!(plan.kind, crate::open::OpenKind::Continue { .. })).unwrap();
        crate::handoff::build(&f.app.ctx.store, &link, &crate::memory::privacy::Scrubber::new(&[]), 24 * 1024).unwrap().text
    };
    native_turn(&paths, AgentKind::Claude, CLAUDE, &folder, "find the heron bug", "It is in the parser.");
    f.app.refresh();
    let sid = f.app.ctx.store.segment(&format!("claude:{CLAUDE}")).unwrap().unwrap().session_id.unwrap();
    f.app.ctx.store.set_keep(&sid).unwrap();
    f.app.reload();
    select(&mut f.app, &sid);
    native_turn(&paths, AgentKind::Claude, CLAUDE, &folder, "fix the heron bug", "Fixed in lexer.rs.");
    f.app.on_key(code(KeyCode::Enter));
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while f.app.reading.is_some() && std::time::Instant::now() < end { f.app.tick(); }
    assert!(render(&mut f.app, 120, 30).contains("continue · 2 turns"), "{}", render(&mut f.app, 120, 30));
    // It goes on while the dialog stands there.
    native_turn(&paths, AgentKind::Claude, CLAUDE, &folder, "test the heron fix", "All heron tests pass.");
    open_in(&mut f.app, "Codex");
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(planned(&f.app).agent, AgentKind::Codex);
    let text = handoff(&f);
    for part in ["fix the heron bug", "test the heron fix", "All heron tests pass."] { assert!(text.contains(part), "misses {part}:\n{text}"); }
    f.app.pending = None;

    // Codex worked, and Claude again. The return to Codex gets what came since.
    native_turn(&paths, AgentKind::Codex, CODEX, &folder, "review the heron fix", "Looks good.");
    f.app.refresh();
    f.app.ctx.store.attach_segment(&format!("codex:{CODEX}"), &sid).unwrap();
    f.app.reload();
    select(&mut f.app, &sid);
    std::thread::sleep(std::time::Duration::from_millis(5));
    native_turn(&paths, AgentKind::Claude, CLAUDE, &folder, "document the heron fix", "Wrote the docs.");
    f.app.on_key(code(KeyCode::Enter));
    let codex = AgentKind::ALL.iter().position(|a| *a == AgentKind::Codex).unwrap();
    if let Some(Dialog::Open(form)) = &mut f.app.dialog { form.focus_row(codex); }
    type_str(&mut f.app, "go on");
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(planned(&f.app).kind, crate::open::OpenKind::Continue { news: true, .. }), "{:?}", planned(&f.app));
    let text = handoff(&f);
    assert!(text.contains("document the heron fix") && text.contains("Wrote the docs."), "{text}");
}

#[test]
fn a_slow_read_holds_only_the_chosen_row() {
    use super::open_dialog::Reading;
    let (mut f, _, _) = login_flow();
    f.app.on_key(code(KeyCode::Enter));
    open_in(&mut f.app, "Codex");
    let (tx, done) = std::sync::mpsc::channel();
    let later = std::time::Instant::now() + std::time::Duration::from_secs(60);
    f.app.reading = Some(Reading { done, until: later, opens: Some(1) });
    f.app.on_key(code(KeyCode::Right));
    f.app.on_key(code(KeyCode::Enter));
    // Nor does a paste or a click change what was confirmed.
    f.app.ctx.cfg.frag.mouse = true;
    if let Some(Dialog::Open(form)) = &mut f.app.dialog { form.focus = super::open_dialog::Focus::Message; }
    f.app.on_paste("something else");
    let row = locate(&mut f.app, "Agy");
    click(&mut f.app, row);
    let Some(Dialog::Open(form)) = &f.app.dialog else { panic!("no dialog") };
    assert!(form.message.text().is_empty() && form.sel == 1 && form.focus == super::open_dialog::Focus::Message);
    assert!(f.app.tick() && f.app.pending.is_none() && matches!(f.app.dialog, Some(Dialog::Open(_))));
    tx.send(Ok(true)).unwrap();
    f.app.tick();
    assert_eq!(planned(&f.app).agent, AgentKind::Codex);

    // It never ends: the agent asks once more for what is missing. And esc leaves.
    for leaves in [false, true] {
        f.app.pending = None;
        f.app.on_key(code(KeyCode::Enter));
        let (_tx, done) = std::sync::mpsc::channel();
        let until = if leaves { later } else { std::time::Instant::now() };
        f.app.reading = Some(Reading { done, until, opens: Some(1) });
        if leaves { f.app.on_key(code(KeyCode::Esc)); }
        f.app.tick();
        assert_eq!((f.app.pending.is_none(), f.app.dialog.is_none()), (leaves, true));
    }
}

/// Another run of the index can find that a session is the beginning of one with a crew.
#[test]
fn a_dialog_follows_a_session_that_was_joined() {
    use super::open_dialog::Reading;
    let (mut f, sid, folder) = crewed();
    let old = f.app.ctx.store.create_session("the beginning", folder.to_str().unwrap(), "external").unwrap();
    f.app.ctx.store.set_keep(&old).unwrap();
    f.app.reload();
    select(&mut f.app, &old);
    f.app.open_detail(&old, None);
    f.app.open_dialog(Some(&old));
    if let Some(Dialog::Open(form)) = &mut f.app.dialog { form.message = "go on".into(); }
    f.app.ctx.store.conn.execute("DELETE FROM sessions WHERE id=?1", [&old]).unwrap();
    f.app.ctx.store.conn.execute("INSERT INTO meta(key, value) VALUES('merged:' || ?1, ?2)", [&old, &sid]).unwrap();
    let (tx, done) = std::sync::mpsc::channel();
    tx.send(Ok(true)).unwrap();
    f.app.reading = Some(Reading { done, until: std::time::Instant::now() + std::time::Duration::from_secs(60), opens: None });
    f.app.tick();
    let Some(Dialog::Open(form)) = &f.app.dialog else { panic!("no dialog") };
    assert_eq!((form.session.as_deref(), form.name.as_str(), &*form.message), (Some(sid.as_str()), "build it", "go on"));
    assert!(form.crew.state.is_some(), "a second crew would be made");
    assert!(matches!(&f.app.screen, Screen::Detail(d) if d.session.id == sid));
}

/// Claude's history is a pipe nobody writes to, so the index cannot end.
#[test]
fn an_index_run_holds_no_key_up() {
    use std::time::{Duration, Instant};
    const CLAUDE: &str = "0190b000-0000-7000-8000-0000000000c2";
    let mut f = fx_on_disk(true);
    let paths = f.app.ctx.paths.clone();
    let folder = f.dir.path().join("app");
    std::fs::create_dir_all(&folder).unwrap();
    native_turn(&paths, AgentKind::Claude, CLAUDE, &folder, "find the heron bug", "It is in the parser.");
    let history = paths.agent_root(AgentKind::Claude).join("history.jsonl");
    assert!(std::process::Command::new("mkfifo").arg(&history).status().unwrap().success());
    let (go_on, wait) = std::sync::mpsc::channel::<()>();
    let writer = std::thread::spawn(move || {
        let _ = wait.recv_timeout(Duration::from_secs(10));
        let pipe = std::fs::OpenOptions::new().write(true).open(&history).unwrap();
        std::fs::remove_file(&history).unwrap();
        drop(pipe);
    });
    let start = Instant::now();
    f.app.on_key(ch('R'));
    f.app.on_key(code(KeyCode::Down));
    f.app.on_key(code(KeyCode::Up));
    // The one that runs may be past what changed since: one more follows.
    f.app.on_key(ch('R'));
    assert!(f.app.tick(), "it says that it works");
    // The team sync would else come before the turns it is for.
    let waits = |f: &Fx| f.app.indexing.as_ref().is_some_and(|indexing| indexing.nudge);
    assert!(waits(&f));
    f.app.indexing.as_mut().unwrap().nudge = false;
    let host = crate::running::tests::info("h9", None, AgentKind::Claude, &folder);
    f.app.came_back(&host, Ok(crate::host::AttachEnd::Detached));
    assert!(waits(&f));
    f.app.on_key(ch('R'));
    assert!(render(&mut f.app, 120, 30).contains("re-indexing…"), "{:?}", f.app.msg.as_ref().map(|msg| &msg.text));
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    native_turn(&paths, AgentKind::Claude, CLAUDE, &folder, "fix the heron bug", "Fixed in lexer.rs.");
    go_on.send(()).unwrap();
    while f.app.indexing.is_some() {
        assert!(start.elapsed() < Duration::from_secs(30), "it does not end");
        f.app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
    writer.join().unwrap();
    assert!(f.app.msg.is_none(), "{:?}", f.app.msg.as_ref().map(|msg| &msg.text));
    let segment = f.app.ctx.store.segment(&format!("claude:{CLAUDE}")).unwrap().unwrap();
    assert_eq!(f.app.ctx.store.session(&segment.session_id.unwrap()).unwrap().turns, 2);
}

#[test]
fn a_late_branch_shows_only_in_its_own_dialog() {
    use std::time::{Duration, Instant};
    use super::open_dialog::BranchOf;
    let (mut f, sid, _) = login_flow();
    let look = |f: &mut Fx, session: &str| {
        f.app.on_key(code(KeyCode::Esc));
        f.app.open_dialog(Some(&sid));
        let Some(Dialog::Open(form)) = &mut f.app.dialog else { panic!("no dialog") };
        assert!(form.place.ends_with(" · master") && f.app.branch.is_none(), "{}", form.place);
        form.place = "~/app".into();
        let (tx, done) = std::sync::mpsc::channel();
        f.app.branch = Some(BranchOf { session: session.into(), place: "~/app".into(), done, until: Instant::now() + Duration::from_secs(60) });
        assert!(f.app.tick(), "the dialog is there and goes on looking");
        tx
    };
    let place = |f: &Fx| match &f.app.dialog { Some(Dialog::Open(form)) => form.place.clone(), _ => panic!("no dialog") };
    for (session, shows) in [(sid.as_str(), "~/app · late"), ("another", "~/app")] {
        let tx = look(&mut f, session);
        assert_eq!(place(&f), "~/app");
        tx.send(Some("late".into())).unwrap();
        f.app.tick();
        assert_eq!((place(&f).as_str(), f.app.branch.is_none()), (shows, true));
    }
    // git never answers.
    let _tx = look(&mut f, &sid);
    f.app.branch.as_mut().unwrap().until = Instant::now();
    f.app.tick();
    assert!(f.app.branch.is_none() && place(&f) == "~/app");
}

#[test]
fn a_delete_needs_its_whole_list_in_sight() {
    for (w, h) in [(100, 8), (160, 8), (60, 16), (50, 30), (120, 30)] {
        let (mut f, sid, _) = login_flow();
        f.app.ctx.store.conn.execute("DELETE FROM segments WHERE agent='agy'", []).unwrap();
        select(&mut f.app, &sid);
        f.app.on_key(ch('d'));
        f.app.on_key(code(KeyCode::Tab));
        let Some(Dialog::Delete(form)) = &mut f.app.dialog else { panic!("no delete dialog") };
        let files: Vec<_> = form.files.iter().map(|file| file.path.clone()).collect();
        // As with many transcripts.
        for n in 0..30 { form.warning.insert(1, format!("  [codex] /sessions/rollout-{n}.jsonl")); }
        type_str(&mut f.app, "yes");
        // Nothing of it was drawn yet.
        f.app.on_key(code(KeyCode::Enter));
        assert!(f.app.dialog.is_some() && files.iter().all(|file| file.exists()), "{w}x{h}");
        let none = render(&mut f.app, w, 4);
        assert!(none.contains("too short for the list") && !none.contains(" of "), "{none}");
        let first = render(&mut f.app, w, h);
        assert!(first.contains("Type yes to confirm: yes") && first.contains("to the end, then enter"), "{w}x{h}:\n{first}");
        f.app.on_key(code(KeyCode::Enter));
        assert!(f.app.dialog.is_some() && files.iter().all(|file| file.exists()), "{w}x{h}");
        let mut seen = first;
        for _ in 0..60 {
            f.app.on_key(code(KeyCode::PageDown));
            seen += &render(&mut f.app, w, h);
        }
        for n in 0..30 { assert!(seen.contains(&format!("rollout-{n}.jsonl")), "{w}x{h} misses {n}"); }
        let last = render(&mut f.app, w, h);
        assert!(last.contains("Purging is irreversible") && !last.contains("then enter"), "{w}x{h}:\n{last}");
        // Back up in the list it still counts as read.
        f.app.on_key(code(KeyCode::Up));
        render(&mut f.app, w, h);
        f.app.on_key(code(KeyCode::Enter));
        assert!(f.app.dialog.is_none() && files.iter().all(|file| !file.exists()), "{w}x{h}: {:?}", f.app.msg.as_ref().map(|msg| &msg.text));
    }
}

#[test]
fn dialog_shows_continue_new_and_news() {
    let (mut f, sid, _) = login_flow();
    f.app.on_key(code(KeyCode::Enter));
    for (w, h) in [(120, 30), (60, 16)] {
        let out = render(&mut f.app, w, h);
        for text in ["Open \"login flow\"", "master", "▌ Open in", "Claude•", "continue · 2 turns · ", "Message   optional, just type", "enter", "esc"] {
            assert!(out.contains(text), "{w}x{h} misses {text}:\n{out}");
        }
        // All of them have no room in the small one, which shows the chosen one alone.
        if w > 60 { for text in ["Codex ", "Agy•", "Copilot "] { assert!(out.contains(text), "{w}x{h} misses {text}:\n{out}"); } }
        assert!(!out.contains("gets what") && !out.contains("Changes"), "Claude worked last: {out}");
    }
    open_in(&mut f.app, "Codex");
    assert!(render(&mut f.app, 120, 30).contains("new · gets a handoff"));
    // Agy continues with news, which needs a message.
    open_in(&mut f.app, "Agy");
    assert!(render(&mut f.app, 120, 30).contains("continue · 1 turn · 3 days ago · gets what changed since"));
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("write a first message to hand over"), "{out}");
    // The cursor is in the message field: letters are text there.
    type_str(&mut f.app, "fix x");
    assert!(render(&mut f.app, 120, 30).contains("fix x"));
    f.app.on_key(code(KeyCode::Enter));
    let plan = planned(&f.app);
    assert_eq!((plan.agent, plan.session.as_deref()), (AgentKind::Agy, Some(sid.as_str())));
    assert!(matches!(plan.kind, crate::open::OpenKind::Continue { news: true, .. }));
    assert!(plan.args.last().unwrap().to_string_lossy().ends_with("\n\nfix x"));
    assert!(f.app.dialog.is_none());

    // The user can leave the news out.
    f.app.pending = None;
    f.app.on_key(code(KeyCode::Enter));
    open_in(&mut f.app, "Agy");
    to_field(&mut f.app, super::open_dialog::Focus::Changes);
    f.app.on_key(code(KeyCode::Right));
    assert!(!render(&mut f.app, 120, 30).contains("gets what"));
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(planned(&f.app).kind, crate::open::OpenKind::Continue { news: false, .. }));

    // esc leaves nothing behind.
    f.app.pending = None;
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(code(KeyCode::Esc));
    assert!(f.app.dialog.is_none() && f.app.pending.is_none());
    let links: i64 = f.app.ctx.store.conn.query_row("SELECT COUNT(*) FROM agent_links", [], |r| r.get(0)).unwrap();
    assert_eq!(links, 0);
}

#[test]
fn second_agent_while_one_works_warns() {
    let (mut f, sid, folder) = login_flow();
    f.app.ctx.cfg.frag.mouse = false;
    f.app.on_key(code(KeyCode::Enter));
    // The other window started after the dialog opened.
    let lock = crate::launch::ActiveSessionLock::try_acquire_agent(&f.app.ctx.paths, &sid, AgentKind::Claude).unwrap();
    // The same agent cannot run it twice.
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
    assert!(render(&mut f.app, 120, 30).contains("Claude already runs this session"));
    open_in(&mut f.app, "Codex");
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Claude is working in this session") && out.contains("working"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(planned(&f.app).agent, AgentKind::Codex);
    drop(lock);

    // An agent that works in the background counts too.
    f.app.pending = None;
    hosted(&mut f, "h1", Some(&sid), AgentKind::Agy, &folder, RunState::Works);
    f.app.open_detail(&sid, None);
    f.app.on_key(code(KeyCode::Enter)); // the dialog, from the history
    let out = render(&mut f.app, 120, 30);
    assert!(out.lines().any(|line| line.contains("Open in") && line.contains("Agy ⣾")), "{out}");
    f.app.on_key(code(KeyCode::Enter)); // Claude, the one used last
    assert!(f.app.pending.is_none());
    assert!(render(&mut f.app, 120, 30).contains("Agy is working in this session"));
    // A click on the same agent leaves the warning, so that a double click is a yes too; another choice takes it back.
    f.app.ctx.cfg.frag.mouse = true;
    let at = locate(&mut f.app, "Claude•");
    click(&mut f.app, at);
    assert!(render(&mut f.app, 120, 30).contains("Agy is working in this session") && f.app.pending.is_none());
    click(&mut f.app, at);
    assert_eq!(planned(&f.app).agent, AgentKind::Claude);
}

#[test]
fn open_message_preserves_paste_and_refuses_over_100_kib() {
    let (mut f, _, folder) = login_flow();
    f.app.cwd = folder.to_string_lossy().into_owned();
    f.app.on_key(ch('n'));
    f.app.on_key(code(KeyCode::Tab));
    let exact = format!("\n\tkey: 'value'\n{}\n", "z".repeat(20_000));
    f.app.on_paste(&exact);
    f.app.on_key(code(KeyCode::Enter));
    let sent = planned(&f.app).args.last().unwrap().to_str().unwrap();
    assert_eq!(sent.strip_prefix("--prompt-interactive=").unwrap_or(sent), exact);

    f.app.pending = None;
    f.app.on_key(ch('n'));
    f.app.on_key(code(KeyCode::Tab));
    f.app.on_paste(&"z".repeat(100 * 1024 + 1));
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
    let out = render(&mut f.app, 60, 8);
    assert!(out.contains("100 KiB"), "{out}");
}

#[test]
fn short_open_dialog_keeps_agent_message_and_error_visible() {
    let (mut f, _, _) = login_flow();
    f.app.on_key(code(KeyCode::Enter));
    open_in(&mut f.app, "Agy");
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
    for (w, h) in [(120, 30), (60, 16), (60, 8)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("Agy•") && out.contains("Message") && out.contains("write a first message to hand over"), "{w}x{h}:\n{out}");
        for line in out.lines().filter_map(|line| {
            let (_, rest) = line.split_once('│')?;
            let (body, _) = rest.rsplit_once('│')?;
            Some(body.trim())
        }).filter(|body| !body.is_empty()) {
            eprintln!("{line}");
        }
    }
}

#[test]
fn vanished_host_says_stopped() {
    let (mut f, sid, folder) = login_flow();
    hosted(&mut f, "h1", Some(&sid), AgentKind::Claude, &folder, RunState::Works);
    std::fs::remove_file(f.dir.path().join("hosts/h1.json")).unwrap();
    f.app.follow_running();
    assert_eq!(f.app.state_word(&sid), "stopped");
}

#[test]
fn quit_names_work_attached_elsewhere_and_offers_pause_for_local_hosts() {
    let (mut f, sid, folder) = login_flow();
    let dir = f.dir.path().join("hosts");
    let attached = HostInfo { attached: true, ..crate::running::tests::info("a", Some(&sid), AgentKind::Claude, &folder) };
    crate::running::tests::put(&dir, &attached);
    f.app.hosts = Some(dir);
    f.app.on_key(ch('q'));
    let out = render(&mut f.app, 120, 30);
    assert!(!f.app.quit && out.contains("Claude") && out.contains("open in another window"), "{out}");
    assert!(!out.contains("Pause"), "{out}");
}

/// The record of a herdr tab frag opened for Claude in this session.
fn tab_record(app: &App, sid: &str, pane: &str) {
    crate::running::record(&app.ctx.store, &crate::running::Start {
        id: pane.into(), session: Some(sid.into()), agent: AgentKind::Claude, native: None, cwd: app.cwd.clone().into(),
        tab: Some("w1:t2".into()), before: Vec::new(), workspace: "personal".into(), started_at: crate::model::now_ms() - 12 * 60_000, process: None,
    }).unwrap();
}

/// A host as its state file shows it, in the app's own folder of hosts.
fn hosted(f: &mut Fx, id: &str, sid: Option<&str>, agent: AgentKind, cwd: &std::path::Path, state: RunState) {
    let dir = f.dir.path().join("hosts");
    let info = HostInfo { state, ..crate::running::tests::info(id, sid, agent, cwd) };
    crate::running::tests::put(&dir, &info);
    crate::running::tests::recorded(&f.app.ctx.store, &info);
    f.app.hosts = Some(dir);
    f.app.poll_running();
    f.app.reload();
}

fn select(app: &mut App, sid: &str) {
    app.sel = app.sessions.iter().position(|s| s.id == sid).unwrap();
}

fn attaching(app: &App) -> &str {
    match &app.pending {
        Some(Pending::Attach(host)) => &host.id,
        other => panic!("not attaching: {other:?}, {:?}", app.msg.as_ref().map(|m| &m.text)),
    }
}

#[test]
fn the_list_says_what_runs_in_plain_words() {
    let (mut f, sid, folder) = login_flow();
    select(&mut f.app, &sid);
    let row = |app: &mut App, w: u16| render(app, w, 16).lines().find(|l| l.contains("login flow")).unwrap().to_string();
    assert!(!render(&mut f.app, 120, 16).contains("native"));
    for (state, word) in [(RunState::Works, "works"), (RunState::NeedsYou, "needs you"), (RunState::Idle, "idle"),
                          (RunState::Done, "done")] {
        hosted(&mut f, "h1", Some(&sid), AgentKind::Claude, &folder, state);
        for w in [120, 60] {
            assert!(row(&mut f.app, w).contains(word), "{w}: {}", row(&mut f.app, w));
        }
    }
    // With two agents the one that asks comes first.
    hosted(&mut f, "h2", Some(&sid), AgentKind::Agy, &folder, RunState::NeedsYou);
    assert!(row(&mut f.app, 120).contains("needs you"));
    std::fs::remove_dir_all(f.dir.path().join("hosts")).unwrap();
    f.app.follow_running();
    assert!(row(&mut f.app, 120).contains("  done "), "it ended while nobody looked");
    let lock = crate::launch::ActiveSessionLock::try_acquire(&f.app.ctx.paths, &sid).unwrap();
    f.app.finished.clear();
    f.app.reload();
    assert!(row(&mut f.app, 120).contains("  open "));
    drop(lock);
}

/// A host frag can end: a process of its own that only sleeps.
fn sleeper(f: &mut Fx, id: &str, sid: &str, agent: AgentKind, folder: &std::path::Path) -> std::process::Child {
    let child = std::process::Command::new("/usr/bin/sleep").arg("60").spawn().unwrap();
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
    let start_ticks = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap().parse().unwrap();
    let dir = f.dir.path().join("hosts");
    let info = HostInfo { state: RunState::Idle, pid: child.id() as i32, start_ticks, ..crate::running::tests::info(id, Some(sid), agent, folder) };
    crate::running::tests::put(&dir, &info);
    crate::running::tests::recorded(&f.app.ctx.store, &info);
    f.app.hosts = Some(dir);
    f.app.poll_running();
    f.app.reload();
    select(&mut f.app, sid);
    child
}

/// Its process has no socket to be asked over, so it is reaped here once it was told to end.
fn settle_with(f: &mut Fx, mut child: std::process::Child) {
    let reaper = std::thread::spawn(move || child.wait());
    f.app.settle_stops();
    reaper.join().unwrap().unwrap();
}

fn to_agy(app: &mut App) {
    open_in(app, "Agy");
}

/// Found by hand on 2026-12-24: it was only switched to, and never learned what the others did.
#[test]
fn a_resting_agent_starts_again_with_the_news_or_a_message() {
    let (mut f, sid, folder) = login_flow();
    let child = sleeper(&mut f, "h1", &sid, AgentKind::Agy, &folder);
    // Claude worked after Agy: enter does not go straight to the one that does not know.
    f.app.on_key(code(KeyCode::Enter));
    to_agy(&mut f.app);
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("gets what changed since") && out.contains("idle"), "{out}");
    // As it is.
    to_field(&mut f.app, super::open_dialog::Focus::Changes);
    f.app.on_key(code(KeyCode::Right));
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(attaching(&f.app), "h1");
    // With a message it is told once what that means.
    f.app.pending = None;
    f.app.on_key(code(KeyCode::Enter));
    to_agy(&mut f.app);
    f.app.on_key(code(KeyCode::Tab));
    type_str(&mut f.app, "go");
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none() && f.app.dialog.is_some());
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Agy starts again with your message"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    settle_with(&mut f, child);
    let plan = planned(&f.app);
    assert!(plan.agent == AgentKind::Agy && matches!(plan.kind, crate::open::OpenKind::Continue { news: true, .. }), "{plan:?}");
}

/// What was said about one agent is no yes to the end of another one.
#[test]
fn another_preset_asks_again_before_an_agent_ends() {
    let (mut f, sid, folder) = login_flow();
    let mut children = Vec::new();
    for (id, agent) in [("h1", AgentKind::Claude), ("h2", AgentKind::Codex)] { children.push(sleeper(&mut f, id, &sid, agent, &folder)); }
    for (name, agent) in [("one", "claude"), ("two", "codex")] {
        f.app.ctx.cfg.crews.insert(name.into(), toml::toml! {
            mode = "ask"
            [roles.coordinator]
            agent = agent
        }.into());
    }
    f.app.open_dialog(Some(&sid));
    open_in(&mut f.app, "Crew");
    to_field(&mut f.app, super::open_dialog::Focus::Preset);
    let choose = |f: &mut Fx, name: &str| for _ in 0..3 {
        let crew = &open_form(&f.app).crew;
        if crew.names[crew.at] == name { return; }
        f.app.on_key(code(KeyCode::Right));
    };
    choose(&mut f, "one");
    f.app.on_key(code(KeyCode::Enter));
    assert!(render(&mut f.app, 120, 30).contains("Claude rests in this session and ends first"));
    choose(&mut f, "two");
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Codex rests in this session and ends first"), "{out}");
    // Nor what was said before and does not stand there any more.
    choose(&mut f, "one");
    choose(&mut f, "two");
    f.app.on_key(code(KeyCode::Enter));
    assert!(render(&mut f.app, 120, 30).contains("Codex rests in this session and ends first"));
    for child in &mut children { assert!(child.try_wait().unwrap().is_none()); child.kill().unwrap(); child.wait().unwrap(); }
}

#[test]
fn a_crew_beside_an_agent_that_works_still_says_what_bypass_means() {
    let (mut f, sid, folder) = login_flow();
    hosted(&mut f, "h1", Some(&sid), AgentKind::Agy, &folder, RunState::Works);
    f.app.open_dialog(Some(&sid));
    open_in(&mut f.app, "Crew");
    to_field(&mut f.app, super::open_dialog::Focus::Mode);
    for _ in 0..5 { if open_form(&f.app).crew.mode != Mode::Bypass { f.app.on_key(code(KeyCode::Right)); } }
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("bypass: the agents ask for nothing · Agy is working"), "{out}");
    // What does not stand there any more is no question: the next enter asks it again.
    f.app.on_key(code(KeyCode::Tab));
    type_str(&mut f.app, "go");
    assert!(!render(&mut f.app, 120, 30).contains("ask for nothing"));
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none() && render(&mut f.app, 120, 30).contains("ask for nothing"));
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(f.app.pending, Some(Pending::NewCrew(_))));
}

#[test]
fn an_agent_beside_one_that_works_asks_again_once_the_warning_is_gone() {
    let (mut f, sid, folder) = login_flow();
    hosted(&mut f, "h1", Some(&sid), AgentKind::Agy, &folder, RunState::Works);
    f.app.open_dialog(Some(&sid));
    if let Some(Dialog::Open(form)) = &mut f.app.dialog { form.focus_row(1); }
    let asks = |f: &mut Fx| {
        f.app.on_key(code(KeyCode::Enter));
        assert!(f.app.pending.is_none() && render(&mut f.app, 120, 30).contains("Agy is working in this session"), "{}", render(&mut f.app, 120, 30));
    };
    asks(&mut f);
    f.app.on_key(code(KeyCode::Tab));
    type_str(&mut f.app, "go");
    asks(&mut f);
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(planned(&f.app).agent, AgentKind::Codex);
}

/// The state has a column. A narrow list has no room for one: there it stands behind the title.
#[test]
fn the_state_has_a_column() {
    let (mut f, sid, folder) = login_flow();
    f.app.finished.insert(sid.clone(), true);
    let row = |app: &mut App, w: u16| render(app, w, 30).lines().find(|line| line.contains("login fl")).unwrap().to_owned();
    let place = |app: &mut App, w: u16| {
        let out = render(app, w, 30);
        let at = |line: &str, what: &str| line.find(what).map(|at| line[..at].chars().count());
        let head = out.lines().find(|line| line.contains("Session ") && line.contains("Agents")).unwrap().to_owned();
        (at(&head, "State"), at(&row(app, w), "done"))
    };
    for w in [80, 100, 120, 160] {
        let (head, state) = place(&mut f.app, w);
        assert!(head.is_some() && head == state, "{w}: {}", render(&mut f.app, w, 30));
    }
    assert!(row(&mut f.app, 46).contains("login flow  done "), "{}", row(&mut f.app, 46));
    hosted(&mut f, "h1", Some(&sid), AgentKind::Claude, &folder, RunState::Works);
    let wide = row(&mut f.app, 120);
    assert!(wide.contains(" works  ") && !wide.contains("Claude"), "{wide}");
    for w in [40, 50, 60, 80] { assert!(row(&mut f.app, w).contains(" works"), "{w}: {}", row(&mut f.app, w)); }
    // Wide letters take two cells each.
    let at = f.app.sessions.iter().position(|s| s.id == sid).unwrap();
    f.app.sessions[at].title = "\u{6f22}".repeat(40);
    for w in [50, 80, 120] {
        let out = render(&mut f.app, w, 30);
        assert!(out.lines().any(|line| line.contains('\u{6f22}') && line.contains(" works")), "{w}: {out}");
        assert!(out.contains("Agents"), "{w}: {out}");
    }
}

/// The cursor stands where the keys go: nowhere while an agent is chosen.
#[test]
fn the_new_session_dialog_shows_a_cursor_only_in_a_field() {
    let mut f = fx();
    f.app.on_key(ch('n'));
    let cursor = |app: &App| { let Some(Dialog::Open(form)) = &app.dialog else { panic!("no dialog") }; super::open_dialog::view(app, form, 100, 30).2 };
    assert_eq!(cursor(&f.app), None);
    f.app.on_key(code(KeyCode::Up));
    assert_eq!(cursor(&f.app).map(|(row, _)| row), Some(0));
    f.app.on_key(code(KeyCode::Esc));
    assert_eq!(cursor(&f.app), None, "esc leaves the list, not the dialog");
    f.app.on_key(code(KeyCode::Tab));
    assert!(cursor(&f.app).is_some_and(|(row, _)| row > 0));
}

/// Asked for on 2026-12-28: the folder is found as with fzf-tab, and made when it is not there.
#[test]
fn the_folder_of_a_new_session_is_searched_and_made() {
    use super::open_dialog::Focus;
    let mut f = fx();
    let home = f.app.ctx.paths.home.clone();
    for name in ["work/frag/src", "work/frag-dev", "work/herdr", "work/.git"] { std::fs::create_dir_all(home.join(name)).unwrap(); }
    std::fs::write(home.join("work/freezer"), "").unwrap();
    f.app.cwd = home.join("work/herdr").to_string_lossy().into_owned();
    let folder = |app: &App| open_form(app).folder.clone();
    f.app.on_key(ch('n'));
    f.app.on_key(code(KeyCode::Up));
    let out = render(&mut f.app, 100, 30);
    assert!(out.contains("❯ ~/work/herdr") && out.contains("here") && out.contains("search or write a path"), "{out}");
    // Letters of the name are enough; the arrows and tab go through what is left, `/` into the chosen one.
    type_str(&mut f.app, "~/work/fg");
    let out = render(&mut f.app, 100, 30);
    assert!(out.contains("❯ ~/work/frag ") && out.contains("  ~/work/frag-dev") && out.contains("+ Create ~/work/fg") && out.contains("1/3"), "{out}");
    assert!(!out.contains("freezer") && !out.contains(".git") && !out.contains("❯ ~/work/herdr"), "{out}");
    f.app.on_key(code(KeyCode::Tab));
    assert!(render(&mut f.app, 100, 30).contains("❯ ~/work/frag-dev"));
    f.app.on_key(code(KeyCode::BackTab));
    f.app.on_key(ch('/'));
    assert_eq!(&*open_form(&f.app).search, "~/work/frag/");
    f.app.on_key(code(KeyCode::Down));
    // Enter takes the folder and opens nothing yet.
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!((folder(&f.app).as_str(), open_form(&f.app).focus), ("~/work/frag/src", Focus::Agent));
    assert!(f.app.pending.is_none());
    // Esc leaves the list with what was chosen before.
    f.app.on_key(code(KeyCode::Up));
    type_str(&mut f.app, "herdr");
    f.app.on_key(code(KeyCode::Esc));
    assert_eq!((folder(&f.app).as_str(), open_form(&f.app).search.is_empty()), ("~/work/frag/src", true));
    // One that is not there is made when the session opens, not before.
    f.app.on_key(code(KeyCode::Up));
    f.app.on_paste("~/work/new one/app");
    let out = render(&mut f.app, 100, 30);
    assert!(out.contains("❯ + Create ~/work/new one/app") && out.contains("new folder"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    assert!(render(&mut f.app, 100, 30).contains("~/work/new one/app  new folder") && !home.join("work/new one").exists());
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(planned(&f.app).cwd, home.join("work/new one/app"));
    assert!(home.join("work/new one/app").is_dir());
    // Nor is it made when nothing opens.
    f.app.pending = None;
    f.app.on_key(ch('n'));
    f.app.on_key(code(KeyCode::Up));
    type_str(&mut f.app, "~/work/too long");
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_paste(&"z".repeat(100 * 1024 + 1));
    f.app.on_key(code(KeyCode::Enter));
    assert!(render(&mut f.app, 100, 30).contains("100 KiB") && !home.join("work/too long").exists());
    f.app.on_key(code(KeyCode::Esc));
    // A file is no folder.
    f.app.pending = None;
    f.app.on_key(ch('n'));
    f.app.on_key(code(KeyCode::Up));
    type_str(&mut f.app, "~/work/freezer");
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 100, 30);
    assert!(out.contains("a file, not a folder") && !out.contains("Create") && open_form(&f.app).focus == Focus::Folder, "{out}");
    // On a short screen the list gives way, not the chosen folder nor the fields.
    f.app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    type_str(&mut f.app, "~/work/");
    for (w, h) in SIZES {
        let out = render(&mut f.app, w, h);
        for text in ["Folder", "❯ ~/work", "Open in", "Message"] { assert!(out.contains(text), "{w}x{h} misses {text}: {out}"); }
    }
    // The folder is the same one without its last `/`.
    assert_eq!(super::app::folder_path(&home, "~/work/").unwrap().to_str(), home.join("work").to_str());
}

#[test]
fn a_click_chooses_what_it_is_on() {
    use super::open_dialog::Focus;
    let mut f = fx();
    f.app.ctx.cfg.frag.mouse = true;
    let home = f.app.ctx.paths.home.clone();
    for name in ["work/frag", "work/herdr"] { std::fs::create_dir_all(home.join(name)).unwrap(); }
    f.app.cwd = home.to_string_lossy().into_owned();
    f.app.on_key(ch('n'));
    let press = |app: &mut App, text: &str| { let at = locate(app, text); click(app, at); };
    press(&mut f.app, "Folder    ~");
    type_str(&mut f.app, "~/work/h");
    press(&mut f.app, "~/work/herdr");
    assert_eq!((open_form(&f.app).folder.as_str(), open_form(&f.app).focus), ("~/work/herdr", Focus::Agent));
    // Who goes on by a click means what was found.
    press(&mut f.app, "Folder    ~");
    type_str(&mut f.app, "~/work/fr");
    press(&mut f.app, "Crew");
    assert_eq!((open_form(&f.app).folder.as_str(), opener(&f.app)), ("~/work/frag", "Crew"));
    // Also what the arrows chose without a letter.
    press(&mut f.app, "Folder    ~");
    type_str(&mut f.app, "~/work/");
    f.app.on_key(code(KeyCode::Down));
    press(&mut f.app, "~/work/herdr");
    press(&mut f.app, "Folder    ~");
    f.app.on_key(code(KeyCode::Down));
    let chosen = open_form(&f.app).folders.chosen().unwrap().path.clone();
    assert_ne!(chosen, open_form(&f.app).folder);
    press(&mut f.app, "Crew");
    assert_eq!(open_form(&f.app).folder, chosen);
    press(&mut f.app, "Folder    ~");
    type_str(&mut f.app, "~/work/fr");
    press(&mut f.app, "Crew");
    press(&mut f.app, "plan ");
    assert_eq!((open_form(&f.app).crew.mode, open_form(&f.app).focus), (Mode::Plan, Focus::Mode));
    press(&mut f.app, "optional");
    type_str(&mut f.app, "go");
    assert_eq!(open_form(&f.app).message.text(), "go");
    assert!(f.app.pending.is_none(), "one click opens nothing");
    press(&mut f.app, "Codex");
    press(&mut f.app, "Codex");
    assert_eq!((planned(&f.app).agent, planned(&f.app).cwd.clone()), (AgentKind::Codex, home.join("work/frag")));
}

#[test]
fn enter_attaches_to_a_running_agent() {
    let (mut f, sid, folder) = login_flow();
    hosted(&mut f, "h1", Some(&sid), AgentKind::Claude, &folder, RunState::Idle);
    select(&mut f.app, &sid);
    assert!(render(&mut f.app, 120, 30).contains("x Stop"));
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.dialog.is_none());
    assert_eq!(attaching(&f.app), "h1");

    // With two the dialog asks which; its row switches, and takes no message.
    f.app.pending = None;
    hosted(&mut f, "h2", Some(&sid), AgentKind::Agy, &folder, RunState::Works);
    select(&mut f.app, &sid);
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
    open_in(&mut f.app, "Agy");
    type_str(&mut f.app, "go");
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
    assert!(render(&mut f.app, 120, 30).contains("Agy already runs this session"));
    f.app.on_key(code(KeyCode::Backspace));
    f.app.on_key(code(KeyCode::Backspace));
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(attaching(&f.app), "h2");
}

#[test]
fn an_agent_without_a_session_has_a_row_until_it_is_indexed() {
    let (mut f, _, folder) = login_flow();
    let before = f.app.sessions.len();
    hosted(&mut f, "h9", None, AgentKind::Codex, &folder, RunState::Works);
    assert_eq!(f.app.sessions.len(), before + 1);
    select(&mut f.app, "new:h9");
    let out = render(&mut f.app, 120, 30);
    assert!(out.lines().any(|l| l.contains("▌ stub ") && l.contains("  ⣾ works ") && l.contains("   X     ")), "{out}");
    for key in ['d', 'e', 'v', 'a', 'm'] {
        f.app.on_key(ch(key));
        assert!(f.app.dialog.is_none() && matches!(f.app.screen, Screen::List), "{key}");
    }
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(attaching(&f.app), "h9");

    // Its native session appears: the row becomes that session, and stays selected.
    f.app.pending = None;
    let meta = SegmentMeta { title: Some("new work".into()), started_at: Some(20_000), ..Default::default() };
    let segment = f.app.ctx.store.upsert_segment(&SegmentUpsert {
        agent: AgentKind::Codex, native_id: "n9", transcript_path: "n9", cwd: &folder.to_string_lossy(), meta: &meta,
    }).unwrap();
    let new = f.app.ctx.store.ensure_session_for_segment(&segment).unwrap();
    f.app.follow_running();
    f.app.reload();
    assert_eq!(f.app.sessions.len(), before + 1);
    assert_eq!(f.app.selected().unwrap().id, new);
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(attaching(&f.app), "h9");
}

#[test]
fn a_running_session_is_listed_even_when_the_rules_hide_it() {
    let (mut f, _, folder) = login_flow();
    let meta = SegmentMeta::default();
    let segment = f.app.ctx.store.upsert_segment(&SegmentUpsert {
        agent: AgentKind::Codex, native_id: "empty", transcript_path: "empty", cwd: &folder.to_string_lossy(), meta: &meta,
    }).unwrap();
    let sid = f.app.ctx.store.ensure_session_for_segment(&segment).unwrap();
    f.app.ctx.store.refresh_hidden(&sid).unwrap();
    f.app.reload();
    assert!(f.app.sessions.iter().all(|s| s.id != sid), "the rules hide it");
    hosted(&mut f, "h1", Some(&sid), AgentKind::Codex, &folder, RunState::Idle);
    assert!(f.app.sessions.iter().any(|s| s.id == sid));
}

#[test]
fn enter_on_a_running_session_focuses_it() {
    let (mut f, sid, _) = login_flow();
    let stub = crate::herdr::tests::Stub::new();
    let name = format!("frag-{}-claude", &sid[..8]);
    stub.list(&[(2, &name, "working", None), (3, "someone-elses-claude", "idle", None)]);
    f.app.herdr = Some(stub.herdr());
    tab_record(&f.app, &sid, "w1:p2");
    f.app.herdr_answers();
    f.app.reload();
    select(&mut f.app, &sid);
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("works") && !out.contains("x Stop"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    f.app.settle();
    assert!(f.app.pending.is_none() && f.app.dialog.is_none(), "{:?}", f.app.msg.as_ref().map(|m| &m.text));
    let calls = stub.calls();
    assert_eq!(calls.last().unwrap(), "tab focus w1:t2");
    assert!(!calls.iter().any(|c| c.starts_with("tab create") || c.starts_with("agent start")), "{calls:?}");

    // frag stops no tab and says where to.
    f.app.on_key(ch('x'));
    assert!(f.app.dialog.is_none());
    assert_eq!(f.app.msg.as_ref().unwrap().text, "Claude runs in a herdr tab; close it there");
    // What works in a tab is named on the way out too; there is nothing k could pause.
    f.app.on_key(ch('q'));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("login flow · Claude · works") && !out.contains("Pause"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.quit);

    // Unknown is no state.
    stub.list(&[(2, &name, "unknown", None)]);
    f.app.herdr_answers();
    assert_eq!(f.app.state_word(&sid), "");
    // Gone from herdr: it ended while nobody looked.
    stub.list(&[]);
    f.app.herdr_answers();
    assert_eq!(f.app.state_word(&sid), "done in the background");

    // herdr gives no answer: the list stays, quietly, and nothing is deleted on a guess.
    stub.answer("agent.list.err", "gone");
    f.app.msg = None;
    f.app.herdr_answers();
    assert!(f.app.msg.is_none());
    f.app.on_key(ch('d'));
    assert!(f.app.dialog.is_none());
    assert_eq!(f.app.msg.as_ref().unwrap().text, "herdr: gone");
}

#[test]
fn inside_herdr_the_dialog_starts_a_tab_and_stays() {
    let (mut f, sid, folder) = login_flow();
    f.app.cwd = folder.to_string_lossy().into_owned();
    let stub = crate::herdr::tests::Stub::new();
    f.app.herdr = Some(stub.herdr());
    f.app.hosts = Some(f.dir.path().join("hosts"));
    select(&mut f.app, &sid);
    f.app.on_key(code(KeyCode::Enter));
    assert!(!render(&mut f.app, 120, 30).contains("in the agent returns"));
    f.app.on_key(code(KeyCode::Enter));
    let pending = f.app.pending.take().unwrap();
    f.app.execute(pending);
    f.app.settle();
    assert!(f.app.pending.is_none(), "no terminal is taken");
    assert_eq!(f.app.msg.as_ref().unwrap().text, "Claude runs in a herdr tab");
    assert!(stub.calls().iter().any(|c| c == "tab focus w1:t2"), "{:?}", stub.calls());

    // A new one has a row as soon as herdr lists it, though no transcript names it yet.
    f.app.on_key(ch('n'));
    f.app.on_key(code(KeyCode::Enter));
    let pending = f.app.pending.take().unwrap();
    // As herdr has it once the start returns; the pane was free before.
    f.app.execute(pending);
    stub.list(&[(2, "frag-new-claude", "working", None)]);
    f.app.settle();
    f.app.herdr_answers();
    let row = f.app.sessions.iter().find(|s| s.title == "new Claude session").expect("no row");
    assert_eq!(f.app.state_word(&row.id), "works");
}

#[test]
fn a_running_session_is_not_deleted() {
    let (mut f, sid, folder) = login_flow();
    hosted(&mut f, "h1", Some(&sid), AgentKind::Claude, &folder, RunState::Idle);
    select(&mut f.app, &sid);
    f.app.on_key(ch('d'));
    assert!(f.app.dialog.is_none());
    assert_eq!(f.app.msg.as_ref().unwrap().text, "Claude still runs this session; stop it first");

    // It started while the question was open.
    std::fs::remove_dir_all(f.dir.path().join("hosts")).unwrap();
    f.app.on_key(ch('d'));
    hosted(&mut f, "h1", Some(&sid), AgentKind::Claude, &folder, RunState::Idle);
    f.app.on_key(ch('y'));
    assert_eq!(f.app.ctx.store.session(&sid).unwrap().status, "active");
}

#[test]
fn stop_and_quit_ask_first() {
    let (mut f, sid, folder) = login_flow();
    select(&mut f.app, &sid);
    f.app.on_key(ch('x'));
    assert!(f.app.dialog.is_none(), "nothing runs");

    hosted(&mut f, "h1", Some(&sid), AgentKind::Claude, &folder, RunState::Idle);
    f.app.on_key(ch('x'));
    let out = render(&mut f.app, 60, 16);
    assert!(out.contains("Stop Claude in “login flow”?") && out.contains("esc"), "{out}");
    f.app.on_key(code(KeyCode::Esc));
    assert!(f.app.dialog.is_none());

    // What is idle needs no word.
    f.app.on_key(ch('q'));
    assert!(f.app.quit);
    f.app.quit = false;

    hosted(&mut f, "h1", Some(&sid), AgentKind::Claude, &folder, RunState::Works);
    f.app.on_key(ch('q'));
    assert!(!f.app.quit);
    for (w, h) in [(120, 30), (60, 16)] {
        let out = render(&mut f.app, w, h);
        for text in ["These go on in the background", "login flow · Claude · works", "enter", "Pause", "esc"] {
            assert!(out.contains(text), "{w}x{h} misses {text}:\n{out}");
        }
    }
    f.app.on_key(code(KeyCode::Esc));
    assert!(f.app.dialog.is_none() && !f.app.quit);
    f.app.on_key(ch('q'));
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.quit);
}

#[test]
fn new_session_has_a_folder_field() {
    let (mut f, _, folder) = login_flow();
    f.app.cwd = folder.to_string_lossy().into_owned();
    f.app.on_key(ch('n'));
    let out = render(&mut f.app, 120, 30);
    // The agent used last is preselected.
    assert!(out.contains("New session") && out.contains("Folder") && out.contains("▌ Open in") && out.contains("new session") && opener(&f.app) == "Claude", "{out}");
    assert!(!out.contains("handoff"), "{out}");
    // The folder is the first field.
    f.app.on_key(code(KeyCode::Up));
    assert!(open_form(&f.app).focus == super::open_dialog::Focus::Folder);
    f.app.on_key(code(KeyCode::Enter));
    open_in(&mut f.app, "Codex");
    f.app.on_key(code(KeyCode::Enter));
    let plan = planned(&f.app);
    assert_eq!((plan.agent, plan.session.clone(), plan.cwd.clone()), (AgentKind::Codex, None, folder));
    assert!(plan.args.is_empty());
}

#[test]
fn back_from_an_agent_the_list_says_how_it_ended() {
    let (mut f, sid, folder) = login_flow();
    hosted(&mut f, "h1", Some(&sid), AgentKind::Claude, &folder, RunState::Idle);
    let host = crate::running::tests::info("h1", Some(&sid), AgentKind::Claude, &folder);
    f.app.came_back(&host, Ok(AttachEnd::Detached));
    assert!(f.app.msg.is_none());
    assert_eq!(f.app.selected().unwrap().id, sid);
    // The host may still be indexing: it is gone for the list, which saw the end.
    f.app.came_back(&host, Ok(AttachEnd::Exited(Some(7), "banner\nno credentials\n\n".into())));
    let msg = f.app.msg.as_ref().unwrap();
    assert!(msg.err && msg.text == "Claude ended with exit code 7: no credentials", "{}", msg.text);
    assert_eq!(f.app.state_word(&sid), "");
}

/// The list of a team also has the rows of others, so its rows stand elsewhere than the sessions.
#[test]
fn back_from_an_agent_its_row_is_selected_in_a_team_workspace_too() {
    let mut f = fx();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "rw");
    let sid = team_session(&mut f.app, "t1", "Mine", "private");
    f.app.ctx.store.set_keep(&sid).unwrap();
    let theirs = |app: &App, ids: [&str; 2]| {
        for id in ids { seed_remote_session_cache(&app.ctx.store, "frag-team", id, "Theirs", "bob", Vec::new()); }
        app.ctx.store.conn.execute("UPDATE shared_sessions_cache SET updated_at=?1", [crate::model::now_ms() + 60_000]).unwrap();
    };
    theirs(&f.app, ["r1", "r2"]);
    let folder = std::path::PathBuf::from("/work/team");
    f.app.on_key(ch('w'));
    hosted(&mut f, "h1", Some(&sid), AgentKind::Claude, &folder, RunState::Idle);
    assert_eq!((f.app.workspace.as_str(), f.app.list_rows.len()), ("frag-team", 3));
    select_team_row(&mut f.app, &sid);
    assert_ne!(f.app.sel, 0, "their rows are newer");
    let host = crate::running::tests::info("h1", Some(&sid), AgentKind::Claude, &folder);
    f.app.sel = 0;
    f.app.came_back(&host, Ok(AttachEnd::Detached));
    assert_eq!(f.app.selected().map(|s| s.id.as_str()), Some(sid.as_str()));

    // The row of a new agent turns into its session, and stays selected.
    (f.app.running[0].session, f.app.running[0].workspace) = (None, Some("frag-team".into()));
    f.app.reload();
    select_team_row(&mut f.app, "new:h1");
    f.app.running[0].session = Some(sid.clone());
    theirs(&f.app, ["r3", "r4"]);
    f.app.reload();
    assert_eq!(f.app.selected().map(|s| s.id.as_str()), Some(sid.as_str()));
}

#[test]
fn starting_without_a_folder_for_hosts_is_an_error() {
    let (mut f, _, _) = login_flow();
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(code(KeyCode::Enter));
    let pending = f.app.pending.take().unwrap();
    f.app.execute(pending);
    assert!(f.app.pending.is_none());
    assert!(f.app.msg.as_ref().unwrap().text.contains("no folder for background agents"));
    let links: i64 = f.app.ctx.store.conn.query_row("SELECT COUNT(*) FROM agent_links", [], |r| r.get(0)).unwrap();
    assert_eq!(links, 0);
}

#[test]
fn list_has_one_row_per_session() {
    let (mut f, _, _) = login_flow();
    let out = render(&mut f.app, 140, 14);
    let rows: Vec<&str> = out.lines().filter(|l| l.contains("login flow")).collect();
    assert_eq!(rows.len(), 1, "{out}");
    assert!(rows[0].contains(" C   A   ") && !rows[0].contains("Claude"), "{out}");
    // A narrow list keeps the title and the letters.
    let out = render(&mut f.app, 50, 14);
    assert!(out.lines().any(|l| l.contains("login flow") && l.contains(" C A   ")), "{out}");
}

#[test]
fn settings_workspaces_leave_warns_on_pending_removals() {
    let mut f = fx();
    let ws = crate::config::RemoteWorkspaceCfg {
        name: "eng".into(),
        url: "http://127.0.0.1:1".into(),
        role: "rw".into(),
        projects: vec!["app".into()],
        auto_publish: crate::config::AutoPublishMode::Live,
        allow_insecure_http: true,
        ..Default::default()
    };
    crate::config::save_remote_workspace(&f.app.ctx.paths, &ws).unwrap();
    crate::config::save_workspace_token(&f.app.ctx.paths, "eng", "frag_ws_tok").unwrap();
    f.app.ctx.cfg = Config::load(&f.app.ctx.paths).unwrap();
    join_as(&f.app, "eng", "server", "alice");

    let sid = f.claude_sid.clone();
    f.app.ctx.store.set_session_workspace(&sid, "eng", "private").unwrap();
    // Simulate uploaded rev 1 and unconfirmed removal rev 2.
    f.app.ctx.store.conn.execute(
        "INSERT INTO outbox (workspace, server, actor, url, key, want, rev, sent_json) VALUES ('eng', 'server', 'alice', '', ?1, 'removed', 2, '{\"rev\":1}')",
        [&sid],
    ).unwrap();

    f.app.on_key(ch(','));
    for _ in 0..8 {
        if matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Workspaces) {
            break;
        }
        f.app.on_key(code(KeyCode::Right));
    }
    assert!(matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Workspaces));

    // Pressing x asks and warns about 1 copy still on the server; esc keeps the workspace.
    f.app.on_key(ch('x'));
    let ask_out = render(&mut f.app, 120, 30);
    assert!(ask_out.contains("1 copy") && ask_out.contains("server"), "{ask_out}");
    f.app.on_key(code(KeyCode::Esc));
    assert!(Config::load(&f.app.ctx.paths).unwrap().workspaces.remote.iter().any(|w| w.name == "eng"));

    // Pressing x then y leaves the workspace, clears outbox, resets session, and states already shared stays.
    f.app.on_key(ch('x'));
    f.app.on_key(ch('y'));
    assert!(Config::load(&f.app.ctx.paths).unwrap().workspaces.remote.is_empty());
    let outbox_left: i64 = f.app.ctx.store.conn.query_row("SELECT COUNT(*) FROM outbox WHERE workspace='eng'", [], |r| r.get(0)).unwrap();
    assert_eq!(outbox_left, 0);
    let sess = f.app.ctx.store.session(&sid).unwrap();
    assert_eq!((sess.workspace.as_str(), sess.share_mode.as_str()), ("personal", "private"));
    assert!(f.app.msg.as_ref().is_some_and(|m| m.text.contains("stay with the team")), "{:?}", f.app.msg.as_ref().map(|m| m.text.as_str()));
}

#[test]
fn private_session_with_unconfirmed_removal_shows_status_and_explicit_sync_retries() {
    use std::sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}};

    let mut f = fx_on_disk(true);
    let fail_delete = Arc::new(AtomicBool::new(true));
    let deletes_ok = Arc::new(AtomicUsize::new(0));
    let fail_srv = fail_delete.clone();
    let del_srv = deletes_ok.clone();
    let srv = TestMockServer::spawn(move |method, path, body| {
        use serde_json::json;
        let (status, reply) = match (method, path) {
            ("GET", "/admin/api/workspaces") => (200, json!({"server_id":"server","workspaces":[{"id":"eng","name":"eng","secret_policy":"strict","auto_publish":"live","extra_patterns":[]}]})),
            ("GET", p) if p.starts_with("/v1/workspaces/eng/notes") => (200, json!({"notes":[]})),
            ("GET", p) if p.starts_with("/v1/workspaces/eng/sessions") => (200, json!({"sessions":[]})),
            ("PUT", p) if p.starts_with("/v1/workspaces/eng/sessions/by-source/") => {
                let upload: serde_json::Value = serde_json::from_str(body).unwrap();
                (200, json!({"id":"snap-1","version":1,"turns":upload["turns"].as_array().unwrap().len(),"server_id":"server"}))
            }
            ("DELETE", p) if p.starts_with("/v1/workspaces/eng/sessions/by-source/") => {
                if fail_srv.load(Ordering::SeqCst) {
                    (500, json!({"error":"server down"}))
                } else {
                    del_srv.fetch_add(1, Ordering::SeqCst);
                    let deletion: serde_json::Value = serde_json::from_str(body).unwrap();
                    (200, json!({"ok":true,"deleted":true,"rev":deletion["rev"],"server_id":"server"}))
                }
            }
            _ => (404, json!({})),
        };
        (status, reply.to_string())
    });

    let ws = crate::config::RemoteWorkspaceCfg {
        name: "eng".into(),
        url: format!("http://{}", srv.addr),
        role: "rw".into(),
        projects: vec!["app".into()],
        auto_publish: crate::config::AutoPublishMode::Live,
        allow_insecure_http: true,
        ..Default::default()
    };
    crate::config::save_remote_workspace(&f.app.ctx.paths, &ws).unwrap();
    crate::config::save_workspace_token(&f.app.ctx.paths, "eng", "frag_ws_tok").unwrap();
    let state = crate::workspace::WorkspaceRuntimeMeta { server_id: Some("server".into()), actor: Some("alice".into()), ..Default::default() };
    crate::workspace::save_workspace_state(&f.app.ctx.paths, "eng", state).unwrap();
    f.app.ctx.cfg = Config::load(&f.app.ctx.paths).unwrap();

    join_as(&f.app, "eng", "server", "alice");
    // Upload session S to eng.
    let sid = f.claude_sid.clone();
    let old_ts = crate::model::now_ms() - 60_000;
    f.app.ctx.store.conn.execute("UPDATE segments SET last_activity_at=?1 WHERE session_id=?2", rusqlite::params![old_ts, &sid]).unwrap();
    f.app.ctx.store.conn.execute("UPDATE items SET ts=?1", [old_ts]).unwrap();
    crate::sync::share(&f.app.ctx.store, &sid, "eng").unwrap();
    assert_eq!(crate::sync::flush(&f.app.ctx.store, &f.app.ctx.paths, "eng").unwrap().sent, 1);

    // Switch to eng tab and press p to make S private.
    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "eng");
    f.app.on_key(ch('p'));

    // Before removal finishes: list says "removing…", detail says still on server.
    let list_pending = render(&mut f.app, 120, 30);
    assert!(list_pending.contains("removing…"), "expected removing…:\n{list_pending}");
    f.app.on_key(ch('v'));
    let detail_pending = render(&mut f.app, 120, 30);
    assert!(!detail_pending.contains("this session stays on this machine"), "{detail_pending}");
    assert!(detail_pending.contains("server"), "{detail_pending}");
    f.app.on_key(code(KeyCode::Esc));

    // Removal fails with 500 and enters backoff.
    assert_eq!(crate::sync::flush(&f.app.ctx.store, &f.app.ctx.paths, "eng").unwrap().removed, 0);
    f.app.reload();
    let list_failed = render(&mut f.app, 120, 30);
    assert!(list_failed.contains("still shared"), "expected still shared:\n{list_failed}");
    f.app.on_key(ch('v'));
    let detail_failed = render(&mut f.app, 120, 30);
    assert!(detail_failed.contains("server down"), "expected failure reason in detail:\n{detail_failed}");
    f.app.on_key(code(KeyCode::Esc));

    // Server recovers. Regular flush is still in backoff; explicit sync (R) retries at once.
    fail_delete.store(false, Ordering::SeqCst);
    assert_eq!(crate::sync::flush(&f.app.ctx.store, &f.app.ctx.paths, "eng").unwrap().removed, 0);
    f.app.refresh_with_workspace_sync();
    wait_for_sync(&mut f.app, "synced eng:");
    assert_eq!(deletes_ok.load(Ordering::SeqCst), 1, "explicit sync must retry backed-off removal at once");
    let list_done = render(&mut f.app, 120, 30);
    assert!(list_done.contains("private") && !list_done.contains("still shared") && !list_done.contains("removing…"), "{list_done}");
}

#[test]
fn secret_blocked_recovery_reads_server_gate2_reason() {
    let mut f = fx();
    let ws = crate::config::RemoteWorkspaceCfg {
        name: "eng".into(),
        url: "http://127.0.0.1:1".into(),
        role: "rw".into(),
        projects: vec!["app".into()],
        auto_publish: crate::config::AutoPublishMode::Live,
        allow_insecure_http: true,
        ..Default::default()
    };
    crate::config::save_remote_workspace(&f.app.ctx.paths, &ws).unwrap();
    f.app.ctx.cfg = Config::load(&f.app.ctx.paths).unwrap();
    join_as(&f.app, "eng", "server", "alice");

    let sid = f.claude_sid.clone();
    f.app.ctx.store.set_session_workspace(&sid, "eng", "ro").unwrap();
    f.app.ctx.store.set_session_sync_status(&sid, "secret_blocked").unwrap();
    // Server Gate 2 rejected with a rule not active locally.
    f.app.ctx.store.conn.execute(
        "INSERT INTO outbox (workspace, server, actor, url, key, want, rev, last_error) VALUES ('eng', 'server', 'alice', '', ?1, 'shared', 1, 'turn 1: server_custom_rule (CUST****123)')",
        [&sid],
    ).unwrap();

    f.app.on_key(ch('w'));
    assert_eq!(f.app.workspace, "eng");
    f.app.on_key(ch('p'));
    match &f.app.dialog {
        Some(Dialog::ShareSession(form)) => match &form.kind {
            ShareSessionMode::Recovery { findings_summary, .. } => {
                assert_eq!(findings_summary.as_deref(), Some("turn 1: server_custom_rule (CUST****123)"));
            }
            _ => panic!("expected Recovery mode"),
        },
        _ => panic!("expected ShareSession dialog"),
    }
}

#[test]
fn outside_herdr_a_session_with_a_tab_needs_a_second_enter() {
    let (mut f, sid, _) = login_flow();
    tab_record(&f.app, &sid, "w1:p2");
    select(&mut f.app, &sid);
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
    for (w, h) in [(120, 30), (60, 16), (60, 8)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("herdr tab") && out.contains("Claude•"), "{w}x{h}:\n{out}");
    }
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(f.app.pending, Some(Pending::Open(_))));
}

#[test]
fn a_delete_in_herdr_asks_it_again_before_anything_moves() {
    let (mut f, sid, _) = login_flow();
    let stub = crate::herdr::tests::Stub::new();
    f.app.herdr = Some(stub.herdr());
    f.app.list_tabs();
    f.app.settle();
    // Antigravity's files are never moved.
    f.app.ctx.store.conn.execute("DELETE FROM segments WHERE agent='agy'", []).unwrap();
    select(&mut f.app, &sid);
    f.app.on_key(ch('d'));
    f.app.on_key(code(KeyCode::Tab));
    for c in "yes".chars() {
        f.app.on_key(ch(c));
    }
    let Some(Dialog::Delete(form)) = &f.app.dialog else { panic!("no delete dialog") };
    let files: Vec<_> = form.files.iter().map(|file| file.path.clone()).collect();
    render(&mut f.app, 120, 30);
    // A tab took the session while the question was open; the list frag holds does not show it.
    stub.list(&[(7, "", "working", Some("019f0000-0000-7000-8000-0000000000c1"))]);
    f.app.on_key(code(KeyCode::Enter));
    let msg = f.app.msg.as_ref().unwrap();
    assert!(msg.err && msg.text.contains("still runs this session"), "{}", msg.text);
    assert!(files.iter().all(|file| file.exists()));
}

#[test]
fn a_move_waits_for_herdr_beside_the_window() {
    let (mut f, _, folder) = login_flow();
    f.app.ctx.store = Store::open(&f.app.ctx.paths.db).unwrap();
    let stub = crate::herdr::tests::Stub::new();
    let sid = crate::running::tests::native(&f.app.ctx.store, AgentKind::Claude, "one", &folder, 100);
    let target = f.app.ctx.store.create_session("target", "/w", "frag").unwrap();
    let segment = f.app.ctx.store.session_segments(&sid).unwrap().remove(0);
    f.app.herdr = Some(stub.herdr());
    f.app.list_tabs();
    f.app.settle();
    let move_it = |f: &mut Fx| {
        let targets = vec![f.app.ctx.store.session(&target).unwrap()];
        f.app.dialog = Some(Dialog::Pick(PickForm { stage: PickStage::Target, segs: vec![segment.clone()], seg_sel: 0, targets, sel: 0 }));
        let started = std::time::Instant::now();
        f.app.on_key(code(KeyCode::Enter));
        assert!(started.elapsed() < std::time::Duration::from_secs(1) && f.app.msg.as_ref().unwrap().text == "moving…");
        f.app.settle();
        f.app.ctx.store.segment(&segment.id).unwrap().unwrap().session_id
    };
    // A tab took it since herdr was last asked.
    let native = segment.id.split_once(':').unwrap().1;
    stub.answer("agent.list.sleep", "2");
    stub.list(&[(7, "", "working", Some(native))]);
    assert_eq!(move_it(&mut f), Some(sid));
    assert!(f.app.msg.as_ref().unwrap().text.contains("still runs this session"));
    stub.answer("agent.list.sleep", "0");
    stub.list(&[]);
    f.app.list_tabs();
    f.app.settle();
    assert_eq!(move_it(&mut f), Some(target.clone()));
    assert!(f.app.msg.as_ref().unwrap().text.starts_with("attached "));
}

#[test]
fn quit_marks_what_k_pauses() {
    let (mut f, sid, folder) = login_flow();
    // A host that ignores the stop: a child of the test, never the test's own process.
    let mut stubborn = std::process::Command::new("/bin/sh")
        .args(["-c", "trap '' TERM; echo ready; while :; do /usr/bin/sleep 1; done"])
        .stdout(std::process::Stdio::piped()).spawn().unwrap();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(stubborn.stdout.take().unwrap()), &mut String::new()).unwrap();
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", stubborn.id())).unwrap();
    let start_ticks = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap().parse().unwrap();
    let dir = f.dir.path().join("hosts");
    let host = HostInfo { pid: stubborn.id() as i32, start_ticks, ..crate::running::tests::info("h1", Some(&sid), AgentKind::Claude, &folder) };
    crate::running::tests::put(&dir, &host);
    f.app.hosts = Some(dir.clone());
    f.app.poll_running();
    f.app.reload();
    let attached = HostInfo { attached: true, ..crate::running::tests::info("a", Some(&sid), AgentKind::Agy, &folder) };
    crate::running::tests::put(&dir, &attached);
    f.app.on_key(ch('q'));
    for (w, h) in [(120, 30), (60, 16)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("Agy · open in another window") && out.contains("k pauses it"), "{w}x{h}:\n{out}");
    }
    f.app.on_key(ch('k'));
    // Meanwhile the window is there for everything else.
    assert!(!f.app.quit);
    f.app.on_key(ch('?'));
    assert!(matches!(f.app.dialog, Some(Dialog::Help)));
    f.app.on_key(code(KeyCode::Esc));
    f.app.on_key(ch('q'));
    assert!(!f.app.quit && f.app.dialog.is_none());
    assert!(f.app.msg.as_ref().unwrap().text.starts_with("still stopping an agent"));
    f.app.settle_stops();
    let msg = f.app.msg.as_ref().unwrap();
    assert!(!f.app.quit && msg.err && msg.text.starts_with("Claude did not stop"), "{}", msg.text);
    assert_eq!(f.app.running.len(), 2);
    assert!(f.app.stop_failed.contains_key("h1") && !f.app.stop_failed.contains_key("a"));
    select(&mut f.app, &sid);
    f.app.on_key(ch('x'));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Claude did not stop"), "{out}");
    let _ = stubborn.kill();
    let _ = stubborn.wait();
}

#[test]
fn a_new_agent_has_its_row_in_the_workspace_it_started_in() {
    let (mut f, _, folder) = login_flow();
    let dir = f.dir.path().join("hosts");
    let info = crate::running::tests::info("t1", None, AgentKind::Codex, &folder);
    crate::running::tests::put(&dir, &info);
    crate::running::record(&f.app.ctx.store, &crate::running::Start {
        id: "t1".into(), session: None, agent: AgentKind::Codex, native: None, cwd: folder.clone(), tab: None,
        before: Vec::new(), workspace: "team".into(), started_at: 10_000, process: None,
    }).unwrap();
    f.app.hosts = Some(dir);
    f.app.poll_running();
    f.app.reload();
    assert!(f.app.sessions.iter().all(|s| s.id != "new:t1"));
    f.app.workspace = "team".into();
    f.app.reload();
    select(&mut f.app, "new:t1");
    assert!(render(&mut f.app, 120, 30).contains("stub"));
}

#[test]
fn quit_with_k_pauses_what_works_and_closes() {
    let (mut f, sid, folder) = login_flow();
    let child = std::process::Command::new("/usr/bin/sleep").arg("60").spawn().unwrap();
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
    let start_ticks = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap().parse().unwrap();
    let dir = f.dir.path().join("hosts");
    let host = HostInfo { pid: child.id() as i32, start_ticks, ..crate::running::tests::info("h1", Some(&sid), AgentKind::Claude, &folder) };
    crate::running::tests::put(&dir, &host);
    f.app.hosts = Some(dir);
    f.app.on_key(ch('q'));
    f.app.on_key(ch('k'));
    f.app.settle_stops();
    let mut child = child;
    assert!(f.app.quit, "{:?}", f.app.msg.as_ref().map(|m| &m.text));
    assert!(!child.wait().unwrap().success(), "it was stopped");
}

#[test]
fn quit_with_k_asks_again_when_another_window_shows_the_agent_now() {
    let (mut f, sid, folder) = login_flow();
    let mut child = std::process::Command::new("/usr/bin/sleep").arg("60").spawn().unwrap();
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
    let start_ticks = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap().parse().unwrap();
    let dir = f.dir.path().join("hosts");
    let host = HostInfo { pid: child.id() as i32, start_ticks, ..crate::running::tests::info("h1", Some(&sid), AgentKind::Claude, &folder) };
    crate::running::tests::put(&dir, &host);
    f.app.hosts = Some(dir.clone());
    f.app.on_key(ch('q'));
    assert!(render(&mut f.app, 120, 30).contains("Pause them too"));
    crate::running::tests::put(&dir, &HostInfo { attached: true, ..host });
    f.app.on_key(ch('k'));
    let out = render(&mut f.app, 120, 30);
    assert!(!f.app.quit && out.contains("open in another window") && !out.contains("Pause"), "{out}");
    f.app.settle_stops();
    assert!(child.try_wait().unwrap().is_none(), "it goes on");
    child.kill().unwrap();
    child.wait().unwrap();
    // One that has ended meanwhile holds nothing up.
    std::fs::remove_file(dir.join("h1.json")).unwrap();
    f.app.dialog = Some(Dialog::Quit(vec![crate::running::Running { attached: false, ..f.app.running[0].clone() }]));
    f.app.on_key(ch('k'));
    assert!(f.app.quit);
}

#[test]
fn the_note_about_a_start_goes_when_the_agent_is_there() {
    let (mut f, _, folder) = login_flow();
    let host = crate::running::tests::info("h1", None, AgentKind::Claude, &folder);
    let plan = crate::open::OpenPlan {
        session: None, agent: AgentKind::Claude, cwd: folder, kind: crate::open::OpenKind::New { handoff: false },
        link: None, from: None, private: false, workspace: "personal".into(), args: Vec::new(),
    };
    f.app.start_agent_with(&plan, move |_, _| Ok(host));
    assert_eq!(f.app.msg.as_ref().unwrap().text, "starting the agent…");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while f.app.pending.is_none() {
        assert!(std::time::Instant::now() < end, "{:?}", f.app.msg.as_ref().map(|m| &m.text));
        f.app.tick();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(f.app.msg.is_none(), "{:?}", f.app.msg.as_ref().map(|m| &m.text));
}

#[test]
fn a_quit_while_an_agent_stops_is_not_lost() {
    for opened in [false, true] {
        let (mut f, sid, folder) = login_flow();
        let mut child = std::process::Command::new("/usr/bin/sleep").arg("60").spawn().unwrap();
        // Halted, it cannot end before the test has looked.
        unsafe { libc::kill(child.id() as i32, libc::SIGSTOP) };
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
        let start_ticks = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap().parse().unwrap();
        let dir = f.dir.path().join("hosts");
        let host = HostInfo { pid: child.id() as i32, start_ticks, ..crate::running::tests::info("h1", Some(&sid), AgentKind::Claude, &folder) };
        crate::running::tests::put(&dir, &host);
        f.app.hosts = Some(dir);
        f.app.poll_running();
        f.app.reload();
        select(&mut f.app, &sid);
        f.app.on_key(ch('x'));
        f.app.on_key(code(KeyCode::Enter));
        assert_eq!(f.app.state_word(&sid), "stopping");
        f.app.on_key(ch('x'));
        assert!(f.app.dialog.is_none() && f.app.msg.as_ref().unwrap().text == "it is stopping already");
        f.app.on_key(ch('q'));
        // Whoever opens something meanwhile stays.
        if opened { f.app.on_key(ch('?')); }
        unsafe { libc::kill(child.id() as i32, libc::SIGCONT) };
        f.app.settle_stops();
        assert_eq!(f.app.quit, !opened);
        let _ = child.wait();
    }
}

#[test]
fn a_stalled_pre_open_pull_leaves_start_and_input_responsive() {
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    let mut f = fx_on_disk(true);
    let paths = f.app.ctx.paths.clone();
    let folder = f.dir.path().join("project");
    std::fs::create_dir(&folder).unwrap();
    let (seen, waiting) = channel();
    let (release, held) = channel();
    let server = crate::host::agent::tests::workspace_server(&paths, &folder, move || {
        seen.send(()).unwrap();
        let _ = held.recv_timeout(Duration::from_secs(5));
    });
    let plan = crate::open::OpenPlan {
        session: None, agent: AgentKind::Claude, cwd: folder, kind: crate::open::OpenKind::New { handoff: false },
        link: None, from: None, private: false, workspace: "eng".into(), args: Vec::new(),
    };
    let (pulled, finished) = channel();
    let start = Instant::now();
    f.app.start_agent_with(&plan, move |_, cwd| {
        let start = Instant::now();
        crate::sync::before_open(&paths, crate::sync::Scope::Folder(cwd.to_owned()));
        pulled.send(start.elapsed()).unwrap();
        anyhow::bail!("stub finished")
    });
    let start_elapsed = start.elapsed();
    waiting.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(finished.try_recv().is_err(), "the pull must still be waiting");
    let before = f.app.sel;
    f.app.on_key(ch('j'));
    assert_ne!(before, f.app.sel);
    for (width, height) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        assert!(render(&mut f.app, width, height).contains("Write docs"));
    }
    let pull_elapsed = finished.recv_timeout(Duration::from_millis(2300)).unwrap();
    assert!(pull_elapsed < Duration::from_millis(2200), "pull took {pull_elapsed:?}");
    let _ = release.send(());
    server.join().unwrap();
    assert!(start_elapsed < Duration::from_secs(1), "starting blocked input for {start_elapsed:?}");
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        f.app.tick();
        if f.app.msg.as_ref().is_some_and(|msg| msg.err && msg.text == "stub finished") {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("drawing thread did not receive the host result");
}

#[test]
fn a_late_agent_takes_the_screen_from_no_dialog() {
    let mut f = fx_on_disk(true);
    f.app.hosts = Some(f.dir.path().join("hosts"));
    let folder = f.dir.path().join("project");
    std::fs::create_dir(&folder).unwrap();
    let plan = |workspace: &str| crate::open::OpenPlan {
        session: None, agent: AgentKind::Claude, cwd: folder.clone(), kind: crate::open::OpenKind::New { handoff: false },
        link: None, from: None, private: false, workspace: workspace.into(), args: Vec::new(),
    };
    let start = |f: &mut Fx, id: &'static str| {
        f.app.start_agent_with(&plan("personal"), move |_, cwd| Ok(crate::running::tests::info(id, None, AgentKind::Claude, cwd)));
    };
    let settle = |f: &mut Fx| for _ in 0..200 {
        f.app.tick();
        if f.app.pending.is_some() || f.app.msg.as_ref().is_some_and(|m| m.err || !m.text.contains("starting")) { break; }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    start(&mut f, "h1");
    f.app.on_key(ch('?'));
    settle(&mut f);
    assert!(f.app.pending.is_none() && matches!(f.app.dialog, Some(Dialog::Help)));
    assert_eq!(f.app.msg.as_ref().map(|m| (m.text.as_str(), m.err)), Some(("Claude is ready: enter on its row opens it", false)));
    // The same while a search is typed.
    f.app.on_key(code(KeyCode::Esc));
    start(&mut f, "h2");
    f.app.on_key(ch('/'));
    settle(&mut f);
    assert!(f.app.pending.is_none() && f.app.search.is_some());
    f.app.on_key(code(KeyCode::Esc));
    start(&mut f, "h3");
    settle(&mut f);
    assert!(matches!(&f.app.pending, Some(Pending::Attach(host)) if host.id == "h3"), "{:?}", f.app.msg.as_ref().map(|m| &m.text));
}

#[test]
fn a_late_herdr_tab_takes_the_focus_from_no_dialog() {
    let (mut f, sid, folder) = crewed();
    crew_host(&mut f, &sid, &folder);
    let stub = crate::herdr::tests::Stub::new();
    f.app.herdr = Some(stub.herdr());
    let focused = |f: &mut Fx| {
        let pane = crate::herdr::PaneAgent {
            pane: "w1:p7".into(), tab: "w1:t7".into(), name: String::new(), agent: Some(AgentKind::Claude), cwd: folder.clone(), native_id: None, crew: None, state: None,
        };
        f.app.agent_started(AgentKind::Claude, Ok(crate::open::Launched::Tab(pane)));
        f.app.settle();
        stub.calls().iter().filter(|call| call.starts_with("tab focus w1:t7")).count()
    };
    f.app.on_key(ch('?'));
    assert_eq!(focused(&mut f), 0);
    assert!(f.app.msg.as_ref().unwrap().text.contains("runs in a herdr tab") && matches!(f.app.dialog, Some(Dialog::Help)));
    f.app.on_key(code(KeyCode::Esc));
    f.app.on_key(ch('/'));
    assert_eq!(focused(&mut f), 0);
    f.app.on_key(code(KeyCode::Esc));
    f.app.show_crew(&sid, false);
    assert!(matches!(f.app.screen, Screen::Crew(_)));
    assert_eq!(focused(&mut f), 0);
    f.app.screen = Screen::List;
    assert_eq!(focused(&mut f), 1);
}

#[test]
fn a_slow_herdr_holds_up_nothing() {
    let (mut f, sid, folder) = login_flow();
    let stub = crate::herdr::tests::Stub::new();
    stub.answer("agent.list.sleep", "2");
    f.app.herdr = Some(stub.herdr());
    let started = std::time::Instant::now();
    f.app.list_tabs();
    hosted(&mut f, "h1", Some(&sid), AgentKind::Claude, &folder, RunState::Works);
    f.app.follow_running();
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    assert_eq!(f.app.state_word(&sid), "works");
    f.app.settle();
}

#[test]
fn a_session_of_another_account_says_so_in_its_row() {
    let (mut f, sid, _) = login_flow();
    let other = f.dir.path().join("other-account");
    f.app.ctx.paths = f.app.ctx.paths.clone().with_agent_root(AgentKind::Claude, other);
    select(&mut f.app, &sid);
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 120, 30);
    assert!(f.app.pending.is_none() && out.contains("belongs to another account"), "{out}");
    assert!(out.contains("Switch accounts to"), "{out}");
}

// ---------- crews ----------

mod crew;
mod solo;

/// A crew in the session of `login_flow` that no process runs. Its store is the file every process opens.
fn crewed() -> (Fx, String, std::path::PathBuf) {
    let (mut f, _, folder) = login_flow();
    let paths = f.app.ctx.paths.clone();
    let open = || Store::open(&paths.db).unwrap();
    let runner = crate::crew::runner::Runner::create(open(), &paths, CrewDef::built_in(), "default", None, &folder).unwrap();
    let sid = runner.session().to_string();
    drop(runner);
    f.app.ctx.store = open();
    f.app.ctx.store.rename_session(&sid, "build it").unwrap();
    event(&f.app, &sid, Kind::User, "add the button");
    f.app.hosts = Some(f.dir.path().join("hosts"));
    f.app.poll_running();
    f.app.reload();
    select(&mut f.app, &sid);
    (f, sid, folder)
}

/// What a crew's Coordinator made is the crew's to go on with (asked for on 2026-12-26).
#[test]
fn sessions_a_crew_made_are_no_agents_own() {
    let (mut f, sid, folder) = crewed();
    let paths = f.app.ctx.paths.clone();
    let add = |f: &Fx, agent: AgentKind, id: &str, at: i64| {
        let file = crate::homes::transcript_folders(&paths, agent)[0].join(id);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "").unwrap();
        let meta = SegmentMeta { started_at: Some(at), last_activity_at: Some(at), ..Default::default() };
        let segment = f.app.ctx.store.upsert_segment(&SegmentUpsert { agent, native_id: id, transcript_path: &file.to_string_lossy(), cwd: &folder.to_string_lossy(), meta: &meta }).unwrap();
        f.app.ctx.store.attach_segment(&segment, &sid).unwrap();
        f.app.ctx.store.insert_items(&segment, &[crate::model::ParsedItem {
            source_ref: "1".into(), kind: crate::model::ItemKind::Assistant, text: Some(format!("said by {id}")), tool: None, ts: Some(at), starts_turn: false,
        }]).unwrap();
        f.app.ctx.store.conn.execute("UPDATE segments SET turns=3 WHERE id=?1", [&segment]).unwrap();
        segment
    };
    let turn = db::event(&f.app.ctx.store.conn, &sid, db::Entry::new(Kind::Turn, "go").role("coordinator")).unwrap();
    let now = crate::model::now_ms();
    let made = add(&f, AgentKind::Claude, "crews", now);
    db::event(&f.app.ctx.store.conn, &sid, db::Entry::new(Kind::TurnEnd, "").role("coordinator").parent(turn)).unwrap();
    let old: Option<String> = f.app.ctx.store.conn.query_row("SELECT json_extract(runtime_json,'$.natives') FROM crews", [], |r| r.get(0)).unwrap();
    assert_eq!(old, None);
    let agy = add(&f, AgentKind::Agy, "own", now + 60_000);
    // A crew of an earlier version noted nothing: what began in a turn of its Coordinator is its own. A later one did.
    for noted in [false, true] {
        if noted { f.app.ctx.store.conn.execute("UPDATE crews SET runtime_json=json_object('natives',json_array(?1))", [&made]).unwrap(); }
        f.app.reload();
        let list = render(&mut f.app, 120, 30);
        let row = list.lines().find(|line| line.contains("build it")).unwrap();
        assert!(row.contains("A   W") && !row.contains('C'), "{noted}: {list}");
        f.app.on_key(code(KeyCode::Enter));
        for (w, h) in [(120, 30), (60, 16)] {
            let out = render(&mut f.app, w, h);
            assert!(if w > 60 { out.contains("Claude  ") && out.contains("Agy•") && out.contains("Crew•") } else { out.contains("Crew•") }, "{noted} {w}x{h}: {out}");
        }
        f.app.on_key(code(KeyCode::Esc));
    }
    // The crew itself finds its own, and hears of what the user did beside it.
    let store = &f.app.ctx.store;
    assert!(crate::open::current(&paths, store, &sid, AgentKind::Claude).unwrap().is_none());
    assert!(crate::open::by_id(&paths, store, &sid, AgentKind::Claude, "crews").unwrap().unwrap().news);
    let own = add(&f, AgentKind::Claude, "users", now - 1_000);
    let current = crate::open::current(&paths, &f.app.ctx.store, &sid, AgentKind::Claude).unwrap().unwrap();
    assert!(current.native_id == "users" && current.news, "the crew worked since, also with the same agent: {own} {agy}");
}

/// The user goes between a crew and its agents, both ways (asked for on 2026-12-23).
#[test]
fn enter_on_a_crew_asks_unless_it_is_busy() {
    let (mut f, sid, folder) = crewed();
    let list = render(&mut f.app, 120, 30);
    let row = list.lines().find(|line| line.contains("build it")).unwrap().to_owned();
    assert!(row.contains("         W ") && !row.contains("Crew"), "{list}");
    for host in [false, true] {
        // As its process does, which lives on while the crew rests.
        let _held = host.then(|| crate::launch::ActiveSessionLock::try_acquire(&f.app.ctx.paths, &sid).unwrap());
        let _agent = host.then(|| crate::launch::ActiveSessionLock::try_acquire_agent(&f.app.ctx.paths, &sid, AgentKind::Claude).unwrap());
        if host { crew_host(&mut f, &sid, &folder); }
        for state in [db::State::Idle, db::State::Done, db::State::Paused] {
            crew_does(&mut f.app, &sid, state);
            f.app.on_key(code(KeyCode::Enter));
            // While its process lives, enter goes straight in; with nothing left it asks.
            if host {
                f.app.settle();
                assert!(f.app.dialog.is_none() && matches!(f.app.screen, Screen::Crew(_)), "{state:?}: {}", render(&mut f.app, 120, 30));
                f.app.screen = Screen::List;
                continue;
            }
            let out = render(&mut f.app, 120, 30);
            assert!(out.contains("continue · default") && out.contains("Claude") && out.contains("Codex"), "{host} {state:?}: {out}");
            assert!(!out.contains("working"), "{host} {state:?}: {out}");
            f.app.on_key(code(KeyCode::Esc));
            assert!(matches!(f.app.screen, Screen::List));
        }
        crew_does(&mut f.app, &sid, db::State::NeedsYou);
        f.app.on_key(code(KeyCode::Enter));
        f.app.settle();
        assert!(f.app.dialog.is_none() && matches!(f.app.screen, Screen::Crew(_)), "{host}: {}", render(&mut f.app, 120, 30));
        f.app.screen = Screen::List;
    }
    // From the details it asks also then: the way to another agent.
    crew_does(&mut f.app, &sid, db::State::Idle);
    f.app.reload();
    select(&mut f.app, &sid);
    f.app.on_key(ch('v'));
    f.app.on_key(code(KeyCode::Enter));
    f.app.settle();
    assert!(render(&mut f.app, 120, 30).contains("continue · default"), "{}", render(&mut f.app, 120, 30));
    f.app.on_key(code(KeyCode::Enter));
    f.app.settle();
    assert!(matches!(f.app.screen, Screen::Crew(_)), "{}", render(&mut f.app, 120, 30));
}

/// Only one of them holds the session: the one that rests ends first.
/// Agy rests with news waiting, and gets a message; the form is at its second enter.
fn asks_agy_to_go_on(f: &mut Fx) {
    to_agy(&mut f.app);
    f.app.on_key(code(KeyCode::Tab));
    type_str(&mut f.app, "go");
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Agy starts again with your message"), "{out}");
}

#[test]
fn an_agent_starts_again_also_from_the_details() {
    let (mut f, sid, folder) = login_flow();
    let child = sleeper(&mut f, "h1", &sid, AgentKind::Agy, &folder);
    f.app.on_key(ch('v'));
    f.app.on_key(code(KeyCode::Enter));
    asks_agy_to_go_on(&mut f);
    f.app.on_key(code(KeyCode::Enter));
    settle_with(&mut f, child);
    assert_eq!(planned(&f.app).agent, AgentKind::Agy);
}

/// All has stopped, but what it wrote last is still being indexed.
#[test]
fn a_quit_before_the_index_is_done_brings_the_message_back() {
    let (mut f, sid, folder) = login_flow();
    let mut child = sleeper(&mut f, "h1", &sid, AgentKind::Agy, &folder);
    f.app.on_key(code(KeyCode::Enter));
    asks_agy_to_go_on(&mut f);
    f.app.on_key(code(KeyCode::Enter));
    let (tx, done) = std::sync::mpsc::channel();
    f.app.indexing = Some(super::app::Indexing { done, again: false, sync: None, nudge: false });
    let reaper = std::thread::spawn(move || child.wait());
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while f.app.state_word(&sid) == "stopping" {
        assert!(std::time::Instant::now() < end, "it does not stop");
        f.app.tick();
    }
    reaper.join().unwrap().unwrap();
    assert!(f.app.msg.as_ref().is_none_or(|msg| msg.text != "stopped"));
    f.app.on_key(ch('q'));
    assert!(!f.app.quit);
    tx.send((Ok(Default::default()), Ok(0))).unwrap();
    f.app.tick();
    let Some(Dialog::Open(form)) = &f.app.dialog else { panic!("the message is lost") };
    assert!(form.message.text() == "go" && !f.app.quit && f.app.pending.is_none());
}

#[test]
fn a_message_for_an_agent_that_starts_again_is_never_lost() {
    let (mut f, sid, folder) = login_flow();
    let child = sleeper(&mut f, "h1", &sid, AgentKind::Agy, &folder);
    f.app.on_key(code(KeyCode::Enter));
    asks_agy_to_go_on(&mut f);
    f.app.on_key(code(KeyCode::Enter));
    // The user looks at the help while it ends.
    f.app.on_key(ch('?'));
    settle_with(&mut f, child);
    assert!(f.app.pending.is_none() && matches!(f.app.dialog, Some(Dialog::Help)));
    f.app.on_key(code(KeyCode::Esc));
    look(&mut f.app);
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("what was in the way has ended") && out.contains("Message   go"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(planned(&f.app).agent, AgentKind::Agy);
}

#[test]
fn a_message_comes_back_when_the_agent_does_not_start() {
    let (mut f, sid, folder) = login_flow();
    let child = sleeper(&mut f, "h1", &sid, AgentKind::Agy, &folder);
    f.app.on_key(code(KeyCode::Enter));
    asks_agy_to_go_on(&mut f);
    f.app.on_key(code(KeyCode::Enter));
    // Something else is about to open while it ends: one after the other.
    f.app.pending = Some(Pending::Attach(Box::new(crate::running::tests::info("other", None, AgentKind::Codex, &folder))));
    settle_with(&mut f, child);
    assert_eq!(attaching(&f.app), "other");
    f.app.pending = None;
    f.app.tick();
    assert_eq!(planned(&f.app).agent, AgentKind::Agy);
    f.app.pending = None;
    f.app.agent_started(AgentKind::Agy, Err(anyhow::anyhow!("agy is not there")));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("agy is not there") && out.contains("Message   go"), "{out}");
}

#[test]
fn closing_frag_waits_for_a_message_that_was_not_sent() {
    let (mut f, sid, folder) = login_flow();
    let child = sleeper(&mut f, "h1", &sid, AgentKind::Agy, &folder);
    f.app.on_key(code(KeyCode::Enter));
    asks_agy_to_go_on(&mut f);
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(ch('q'));
    settle_with(&mut f, child);
    let out = render(&mut f.app, 120, 30);
    assert!(!f.app.quit && f.app.pending.is_none() && out.contains("this was not opened yet"), "{out}");
}

#[test]
fn a_resting_crew_and_a_resting_agent_both_make_room() {
    let (mut f, sid, folder) = login_flow();
    let paths = f.app.ctx.paths.clone();
    let def = crate::crew::def::CrewDef::built_in();
    // The crew has a connection of its own, so the database has to be a file.
    let _ = std::fs::remove_file(&paths.db);
    std::fs::create_dir_all(paths.db.parent().unwrap()).unwrap();
    f.app.ctx.store.conn.execute("VACUUM INTO ?1", [paths.db.to_str().unwrap()]).unwrap();
    f.app.ctx.store = Store::open(&paths.db).unwrap();
    drop(crate::crew::runner::Runner::create_with_privacy(Store::open(&paths.db).unwrap(), &paths, def, "default", Some(&sid), &folder, false).unwrap());
    let agent = sleeper(&mut f, "h1", &sid, AgentKind::Agy, &folder);
    let crew = std::process::Command::new("/usr/bin/sleep").arg("60").spawn().unwrap();
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", crew.id())).unwrap();
    let start_ticks = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap().parse().unwrap();
    let info = HostInfo { kind: crate::host::HostKind::Crew, pid: crew.id() as i32, start_ticks, ..crate::running::tests::info("c1", Some(&sid), AgentKind::Claude, &folder) };
    crate::running::tests::put(f.app.hosts.as_ref().unwrap(), &info);
    crew_does(&mut f.app, &sid, db::State::Idle);
    assert!(f.app.crew_host(&sid).is_some());
    f.app.on_key(code(KeyCode::Enter));
    asks_agy_to_go_on(&mut f);
    f.app.on_key(code(KeyCode::Enter));
    let mut crew = crew;
    let reaper = std::thread::spawn(move || crew.wait());
    settle_with(&mut f, agent);
    reaper.join().unwrap().unwrap();
    assert_eq!(planned(&f.app).agent, AgentKind::Agy);
}

#[test]
fn a_crew_and_its_agent_make_room_for_each_other() {
    let (mut f, sid, folder) = crewed();
    crew_does(&mut f.app, &sid, db::State::Idle);
    let child = sleeper(&mut f, "h1", &sid, AgentKind::Claude, &folder);
    // Only the agent runs, so enter goes to it; the details ask.
    f.app.on_key(code(KeyCode::Enter));
    f.app.settle();
    assert_eq!(attaching(&f.app), "h1");
    f.app.pending = None;
    f.app.on_key(ch('v'));
    f.app.on_key(code(KeyCode::Enter));
    f.app.settle();
    assert!(render(&mut f.app, 120, 30).contains("continue · default"));
    f.app.on_key(code(KeyCode::Enter));
    f.app.settle();
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Claude rests in this session and ends first"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    f.app.settle();
    settle_with(&mut f, child);
    assert!(matches!(f.app.screen, Screen::Crew(_)), "{}", render(&mut f.app, 120, 30));
}

fn event(app: &App, sid: &str, kind: Kind, text: &str) {
    db::event(&app.ctx.store.conn, sid, db::Entry::new(kind, text)).unwrap();
}

/// The state its runner wrote down, seen by the window.
fn crew_does(app: &mut App, sid: &str, state: db::State) {
    // Another connection, as the runner has.
    db::set_state(&Store::open(&app.ctx.paths.db).unwrap().conn, sid, state).unwrap();
    app.poll_running();
}

fn crew_host(f: &mut Fx, sid: &str, folder: &std::path::Path) {
    let info = HostInfo { kind: crate::host::HostKind::Crew, ..crate::running::tests::info("c1", Some(sid), AgentKind::Claude, folder) };
    crate::running::tests::put(f.app.hosts.as_ref().unwrap(), &info);
    f.app.poll_running();
}

/// Lets the time pass after which the window looks again.
fn look(app: &mut App) {
    std::thread::sleep(std::time::Duration::from_millis(260));
    app.tick_crew();
}

#[test]
fn the_list_shows_what_a_crew_does() {
    use db::State::*;
    let (mut f, sid, folder) = crewed();
    let word = |f: &mut Fx, state| { crew_does(&mut f.app, &sid, state); f.app.state_word(&sid) };
    assert_eq!([Works, Waits, NeedsYou, Paused, Idle].map(|state| word(&mut f, state)), ["stopped", "stopped", "needs you", "paused", ""]);
    crew_host(&mut f, &sid, &folder);
    assert_eq!([Works, Waits, NeedsYou, Idle].map(|state| word(&mut f, state)), ["works", "waits", "needs you", "idle"]);
    crew_does(&mut f.app, &sid, Works);
    // It is asked about like an agent, by its own name.
    f.app.on_key(ch('x'));
    assert!(render(&mut f.app, 120, 30).contains("Stop crew in “build it”?"));
    f.app.on_key(code(KeyCode::Esc));
    f.app.on_key(ch('q'));
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("build it · crew · works") && out.contains("Pause them too"), "{out}");
}

#[test]
fn the_open_dialog_starts_a_crew() {
    let (mut f, sid, folder) = login_flow();
    f.app.ctx.cfg.crews.insert("small".into(), toml::toml! {
        mode = "ask"
        [roles.coordinator]
        agent = "claude"
    }.into());
    f.app.cwd = folder.to_string_lossy().into_owned();
    f.app.on_key(code(KeyCode::Enter));
    open_in(&mut f.app, "Crew");
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Preset    default   small") && out.contains("Mode      ask   edits   auto   plan   bypass") && out.contains("Codex executor"), "{out}");
    to_field(&mut f.app, super::open_dialog::Focus::Preset);
    f.app.on_key(code(KeyCode::Right));
    for (w, h) in SIZES {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("small") && out.contains("Crew") && out.contains("Message"), "{w}x{h}: {out}");
    }
    // The preset brings its mode, and the mode can be another one.
    assert_eq!(open_form(&f.app).crew.mode, Mode::Ask);
    f.app.on_key(code(KeyCode::Down));
    f.app.on_key(code(KeyCode::Left));
    assert_eq!(open_form(&f.app).crew.mode, Mode::Bypass);
    // What is typed on a field with choices is the message.
    f.app.on_key(ch('g'));
    f.app.on_paste("o");
    assert_eq!((open_form(&f.app).message.text(), open_form(&f.app).focus), ("go", super::open_dialog::Focus::Message));
    // Bypass wants a second yes.
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none() && render(&mut f.app, 120, 30).contains("bypass: the agents ask for nothing"));
    f.app.on_key(code(KeyCode::Enter));
    let Some(Pending::NewCrew(new)) = &f.app.pending else { panic!("no crew") };
    assert_eq!((new.session.as_ref(), new.name.as_str(), new.mode), (Some(&sid), "small", Mode::Bypass));
    assert_eq!((&new.cwd, &new.command), (&folder, &Some(db::Command::Message("go".into()))));
}

#[test]
fn open_shared_session_offers_private_crew_continuation() {
    let (mut f, sid, _) = login_flow();
    crate::sync::test_share(&f.app.ctx.store, &sid, "team");
    f.app.open_dialog(Some(&sid));
    assert!(!render(&mut f.app, 120, 30).contains("private"));
    open_in(&mut f.app, "Crew");
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("private"), "{out}");
    to_field(&mut f.app, super::open_dialog::Focus::Team);
    f.app.on_key(code(KeyCode::Right));
    assert!(render(&mut f.app, 120, 30).contains("withdraw"));
    // Only a crew: an agent goes on with the session as it is.
    open_in(&mut f.app, "Agy");
    let out = render(&mut f.app, 120, 30);
    assert!(!out.contains("withdraw") && !out.contains("private"), "{out}");
    open_in(&mut f.app, "Crew");
    type_str(&mut f.app, "go");
    f.app.on_key(code(KeyCode::Enter));
    let Some(Pending::NewCrew(new)) = &f.app.pending else { panic!("no crew") };
    assert_eq!((new.session.as_deref(), new.private), (Some(sid.as_str()), true));
}

#[test]
fn a_share_at_another_server_offers_the_private_crew_too() {
    let (mut f, sid, folder) = login_flow();
    f.app.ctx.store.conn.execute("VACUUM INTO ?1", [f.app.ctx.paths.db.to_str().unwrap()]).unwrap();
    f.app.ctx.store = Store::open(&f.app.ctx.paths.db).unwrap();
    add_remote_ws(&mut f.app, "team", "http://127.0.0.1:9", "rw");
    crate::sync::share(&f.app.ctx.store, &sid, "team").unwrap();
    f.app.ctx.store.conn.execute("UPDATE outbox SET sent_json='{\"rev\":1}'", []).unwrap();
    // Another server is joined now: the share goes on once the first one is back.
    join_as(&f.app, "team", "second", "alice");
    f.app.cwd = folder.to_string_lossy().into_owned();
    f.app.open_dialog(Some(&sid));
    open_in(&mut f.app, "Crew");
    for (w, h) in [(120, 30), (60, 16), (50, 30)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("Shared with team") && out.contains("private"), "{w}x{h}: {out}");
    }
    to_field(&mut f.app, super::open_dialog::Focus::Team);
    f.app.on_key(code(KeyCode::Right));
    assert!(render(&mut f.app, 120, 30).contains("frag withdraws the session from team"));
    f.app.on_key(code(KeyCode::Enter));
    let Some(Pending::NewCrew(new)) = f.app.pending.take() else { panic!("no crew") };
    assert!(new.private);
    crate::crew::runner::Runner::create_with_privacy(
        Store::open(&f.app.ctx.paths.db).unwrap(), &f.app.ctx.paths, CrewDef::built_in(), "default", Some(&sid), &folder, new.private,
    ).unwrap();
    assert_eq!(wish(&f.app, &sid), "removed");
    join_as(&f.app, "team", "server", "alice");
    assert!(f.app.ctx.store.session(&sid).unwrap().stays_here());
}

#[test]
fn creating_private_crew_withdraws_own_shared_session() {
    let (f, sid, folder) = login_flow();
    // The window's store of this test is in memory; the crew needs the session on the disk.
    f.app.ctx.store.conn.execute("VACUUM INTO ?1", [f.app.ctx.paths.db.to_str().unwrap()]).unwrap();
    let store = &Store::open(&f.app.ctx.paths.db).unwrap();
    crate::sync::test_share(store, &sid, "team");
    crate::crew::runner::Runner::create_with_privacy(
        Store::open(&f.app.ctx.paths.db).unwrap(), &f.app.ctx.paths, crate::crew::def::CrewDef::built_in(),
        "default", Some(&sid), &folder, true,
    ).unwrap();
    let row = store.session(&sid).unwrap();
    assert_eq!((row.workspace.as_str(), row.share_mode.as_str()), ("team", "private"));
    let want: String = store.conn.query_row(
        "SELECT want FROM outbox WHERE workspace='team' AND key=?1", [&sid], |r| r.get(0),
    ).unwrap();
    assert_eq!(want, "removed");
    assert!(store.is_crew_session(&sid).unwrap());
}

#[test]
fn a_started_crew_is_in_the_list_and_keeps_its_message_when_no_process_starts() {
    let (mut f, _, folder) = login_flow();
    f.app.ctx.store = Store::open(&f.app.ctx.paths.db).unwrap();
    let command = Some(db::Command::Message("go".into()));
    f.app.execute(Pending::NewCrew(NewCrew { session: None, name: "default".into(), mode: Mode::Ask, cwd: folder, solo: None, command, private: false, form: None }));
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while f.app.msg.as_ref().is_none_or(|msg| !msg.err) {
        assert!(std::time::Instant::now() < end, "no answer");
        f.app.tick_crew();
    }
    assert!(f.app.msg.as_ref().unwrap().text.contains("no folder for background agents"));
    let Screen::Crew(window) = &f.app.screen else { panic!("no window") };
    let sid = window.session.clone();
    assert_eq!(window.input.text(), "go");
    assert_eq!(db::load(&f.app.ctx.store.conn, &sid).unwrap().def.mode, Mode::Ask);
    f.app.on_key(code(KeyCode::Esc));
    assert!(f.app.sessions.iter().any(|s| s.id == sid), "it is in the list");
    // Its session has its crew: the dialog goes on with that.
    f.app.poll_running();
    f.app.open_dialog(Some(&sid));
    assert!(render(&mut f.app, 120, 30).contains("continue · default"));
}

#[test]
fn a_crew_that_cannot_be_made_gives_the_dialog_back() {
    let (mut f, _, folder) = login_flow();
    f.app.cwd = folder.to_string_lossy().into_owned();
    let ask = |f: &mut Fx| {
        f.app.on_key(ch('n'));
        open_in(&mut f.app, "Crew");
        type_str(&mut f.app, "a long first message");
        f.app.on_key(code(KeyCode::Enter));
        f.app.pending.take().expect("a crew")
    };
    let wait = |f: &mut Fx| {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while f.app.crew_calls.under_way > 0 {
            assert!(std::time::Instant::now() < end, "no answer");
            f.app.tick_crew();
        }
    };
    let given_back = |f: &mut Fx, why: &str| {
        let out = render(&mut f.app, 120, 30);
        assert!(matches!(f.app.dialog, Some(Dialog::Open(_))) && out.contains("a long first message") && out.contains(why), "{why}: {out}");
        f.app.on_key(code(KeyCode::Esc));
    };
    // The folder went away before the thread looked.
    let new = ask(&mut f);
    std::fs::rename(&folder, folder.with_file_name("gone")).unwrap();
    f.app.execute(new);
    wait(&mut f);
    given_back(&mut f, "cannot open the folder");
    std::fs::rename(folder.with_file_name("gone"), &folder).unwrap();
    // The crew's definition does not load.
    let new = ask(&mut f);
    f.app.ctx.cfg.crews.insert("default".into(), toml::toml! { mode = "nonsense" }.into());
    f.app.execute(new);
    given_back(&mut f, "nonsense");
    f.app.ctx.cfg.crews.clear();
    // Another dialog is open: it stays, and the draft comes after it.
    let new = ask(&mut f);
    std::fs::rename(&folder, folder.with_file_name("gone")).unwrap();
    f.app.execute(new);
    f.app.on_key(ch('?'));
    wait(&mut f);
    assert!(matches!(f.app.dialog, Some(Dialog::Help)) && f.app.msg.as_ref().unwrap().err);
    f.app.on_key(code(KeyCode::Esc));
    f.app.tick_crew();
    given_back(&mut f, "cannot open the folder");
}

#[test]
fn in_herdr_a_crew_opens_in_a_tab_and_its_window_reports() {
    let (mut f, sid, _) = crewed();
    let stub = crate::herdr::tests::Stub::new();
    f.app.herdr = Some(stub.herdr());
    f.app.herdr_answers();
    for _ in 0..2 { f.app.on_key(code(KeyCode::Enter)); }
    f.app.settle();
    assert!(matches!(f.app.screen, Screen::List));
    assert!(stub.calls().iter().any(|call| call.starts_with("pane run w1:p2 ") && call.ends_with(&format!("crew open {sid} && exit"))), "{:?}", stub.calls());

    // The window in the tab.
    f.app.show_crew(&sid, true);
    f.app.settle();
    crew_does(&mut f.app, &sid, db::State::NeedsYou);
    look(&mut f.app);
    look(&mut f.app);
    f.app.settle();
    f.app.shutdown();
    let calls: Vec<String> = stub.calls().into_iter().filter(|call| call.starts_with("pane re")).collect();
    let [idle, named, asks, _, cleared, gone] = &calls[..] else { panic!("{calls:?}") };
    assert!(idle.contains("report-agent w1:p9") && idle.contains("--state idle") && asks.contains("--state blocked --message needs you"));
    assert!(named.starts_with("pane report-metadata w1:p9") && named.contains(&format!("--token frag={sid}")));
    assert!(cleared.contains("--clear-token frag") && gone.starts_with("pane release-agent w1:p9"));

    // No tab: the crew opens here.
    stub.answer("tab.create.err", "no");
    f.app.screen = Screen::List;
    f.app.open_crew(&sid);
    f.app.settle();
    assert!(matches!(f.app.screen, Screen::Crew(_)) && f.app.msg.as_ref().unwrap().err);
}

#[test]
fn in_herdr_app_agents_and_crews_open_in_tabs() {
    let (mut f, sid, folder) = crewed();
    let stub = crate::herdr_app::tests::Stub::new();
    f.app.herdr_app = Some(stub.app());
    hosted(&mut f, "h1", None, AgentKind::Claude, &folder, RunState::Idle);
    let host = crate::host::list(f.app.hosts.as_ref().unwrap()).remove(0);
    let place = crate::running::Place::Host(host);
    // A second enter while the first is under way opens no second tab.
    for _ in 0..2 { f.app.switch_to(&place); }
    assert_eq!(f.app.msg.as_ref().unwrap().text, "opening its tab…");
    f.app.open_crew(&sid);
    assert_eq!(f.app.msg.as_ref().unwrap().text, "the crew is ready: enter on its row opens it", "one at a time");
    f.app.settle();
    assert!(f.app.pending.is_none(), "this window keeps its screen");
    assert!(f.app.msg.as_ref().unwrap().text.starts_with("Claude is in its tab"));
    let calls = stub.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[0].contains("--label frag.view=h1 --label herdr.space=sp1") && calls[0].ends_with("--id h1 view --back t11"), "{calls:?}");

    let shown = HostInfo { attached: true, state: RunState::Idle, ..crate::running::tests::info("h2", Some(&sid), AgentKind::Codex, &folder) };
    crate::running::tests::put(f.app.hosts.as_ref().unwrap(), &shown);
    f.app.poll_running();
    assert_eq!(f.app.state_word(&sid), "idle", "a tab is no other window");

    f.app.open_crew(&sid);
    f.app.settle();
    assert!(matches!(f.app.screen, Screen::List) && stub.calls()[2].ends_with(&format!("crew open {sid} --back t11")), "{:?}", stub.calls());

    // Typed at a phone: the window has another pane in focus.
    stub.focused("p1");
    f.app.on_key(ch('?'));
    f.app.switch_to(&place);
    f.app.settle();
    assert!(f.app.pending.is_none() && f.app.msg.as_ref().unwrap().text.starts_with("Claude is ready"), "the keys are for the dialog");
    f.app.open_crew(&sid);
    f.app.settle();
    assert!(f.app.msg.as_ref().unwrap().text.starts_with("the crew is ready"));
    f.app.on_key(code(KeyCode::Esc));
    f.app.switch_to(&place);
    f.app.settle();
    let first = f.app.pending.take().unwrap();
    assert!(matches!(&first, Pending::Attach(host) if host.id == "h1"));
    // Something else starts by now: it is not lost.
    f.app.switch_to(&place);
    f.app.pending = Some(first);
    f.app.settle();
    assert!(f.app.pending.take().is_some() && f.app.msg.as_ref().unwrap().text.starts_with("Claude is ready"));
    f.app.open_crew(&sid);
    f.app.settle();
    assert!(matches!(f.app.screen, Screen::Crew(_)));
    assert_eq!(stub.calls().len(), 4);
}

#[test]
fn herdr_app_learns_what_the_window_shows() {
    let (mut f, sid, folder) = crewed();
    assert!(f.app.tell_terminal().is_none(), "another terminal is told nothing");
    f.app.herdr_app = Some(crate::herdr_app::tests::Stub::new().app());
    assert_eq!(f.app.tell_terminal().unwrap(), "\x1b]2;frag\x1b\\\x1b]7501;state=clear\x1b\\");
    assert!(f.app.tell_terminal().is_none(), "once");
    crew_host(&mut f, &sid, &folder);
    f.app.show_crew(&sid, true);
    let mut says = |state| { crew_does(&mut f.app, &sid, state); look(&mut f.app); look(&mut f.app); f.app.tell_terminal().unwrap_or_default() };
    assert_eq!(says(db::State::NeedsYou), "\x1b]2;build it\x1b\\\x1b]7501;state=blocked:app=frag\x1b\\");
    assert!(says(db::State::Idle).contains("state=idle"));
    assert!(says(db::State::Works).contains("state=working"));
    assert!(says(db::State::Idle).contains("state=done"));
    Store::open(&f.app.ctx.paths.db).unwrap().rename_session(&sid, "new name").unwrap();
    look(&mut f.app);
    look(&mut f.app);
    assert_eq!(f.app.tell_terminal().unwrap(), "\x1b]2;new name\x1b\\\x1b]7501;state=done:app=frag\x1b\\", "a new title takes nothing back");
    f.app.terminal_was_away();
    assert!(f.app.tell_terminal().is_some(), "an agent had the terminal meanwhile");
}

#[test]
fn herdr_that_has_not_answered_yet_is_no_error() {
    let (mut f, _, _) = login_flow();
    let stub = crate::herdr::tests::Stub::new();
    f.app.herdr = Some(stub.herdr());
    f.app.refresh();
    assert!(f.app.msg.is_none(), "{:?}", f.app.msg.as_ref().map(|m| &m.text));
    stub.answer("agent.list.err", "gone");
    f.app.herdr_answers();
    f.app.refresh();
    assert_eq!(f.app.msg.as_ref().unwrap().text, "background agents: herdr: gone");
    std::fs::remove_file(stub.path("agent.list.err")).unwrap();
    f.app.herdr_answers();
    assert!(f.app.msg.is_none(), "it answers again");
}

#[test]
fn a_herdr_tab_follows_the_title_of_its_session() {
    let (mut f, sid, _) = login_flow();
    let stub = crate::herdr::tests::Stub::new();
    stub.list(&[(2, "frag-x-claude", "working", None)]);
    f.app.herdr = Some(stub.herdr());
    tab_record(&f.app, &sid, "w1:p2");
    let label = |label: &str| stub.answer("tab.get.json", &serde_json::json!({"result": {"tab": {"label": label}}}).to_string());
    let renames = || stub.calls().into_iter().filter(|c| c.starts_with("tab rename")).collect::<Vec<_>>();
    label("new Claude session");
    f.app.herdr_answers();
    f.app.settle();
    assert_eq!(renames(), ["tab rename w1:t2 login flow"]);
    label("login flow");
    f.app.ctx.store.rename_session(&sid, "sign-in").unwrap();
    // herdr does not answer: it is asked again.
    stub.answer("tab.get.err", "gone");
    f.app.follow_running();
    f.app.settle();
    assert_eq!(renames().len(), 1);
    std::fs::remove_file(stub.path("tab.get.err")).unwrap();
    f.app.follow_running();
    f.app.settle();
    assert_eq!(renames()[1..], ["tab rename w1:t2 sign-in"]);
    f.app.follow_running();
    f.app.settle();
    assert_eq!(renames().len(), 2, "once for each title");
}

#[test]
fn a_crew_can_start_private_and_refuses_teammate_crew() {
    let (mut f, _, folder) = login_flow();
    add_remote_ws(&mut f.app, "frag-team", "http://127.0.0.1:9", "rw");
    f.app.ctx.cfg.workspaces.remote[0].projects = vec!["app".into()];
    crate::config::save_remote_workspace(&f.app.ctx.paths, &f.app.ctx.cfg.workspaces.remote[0]).unwrap();
    let meta = crate::workspace::WorkspaceRuntimeMeta { joined_at: Some(1), server_id: Some("server".into()), actor: Some("alice".into()), ..Default::default() };
    crate::workspace::save_workspace_state(&f.app.ctx.paths, "frag-team", meta).unwrap();

    // New session in team folder -> Crew -> Team makes it private -> Enter accepts it.
    f.app.cwd = folder.to_string_lossy().into_owned();
    f.app.on_key(ch('n'));
    open_in(&mut f.app, "Crew");
    let before = render(&mut f.app, 120, 30);
    assert!(before.contains("The team frag-team reads this session"), "{before}");
    to_field(&mut f.app, super::open_dialog::Focus::Team);
    f.app.on_key(code(KeyCode::Right));
    let after = render(&mut f.app, 120, 30);
    assert!(after.contains("Private: stays on this machine"), "{after}");
    f.app.on_key(code(KeyCode::Enter));
    let Some(Pending::NewCrew(new)) = f.app.pending.take() else { panic!("expected Pending::NewCrew, dialog: {:?}", render(&mut f.app, 120, 30)); };
    assert!(new.private);
    // Stored private in DB before the crew process starts, with nothing queued for the team.
    let runner = crate::crew::runner::Runner::create_with_privacy(
        Store::open(&f.app.ctx.paths.db).unwrap(), &f.app.ctx.paths,
        crate::crew::def::CrewDef::built_in(), &new.name, new.session.as_deref(), &new.cwd, new.private,
    ).unwrap();
    let priv_sid = runner.session().to_owned();
    drop(runner);
    let priv_store = Store::open(&f.app.ctx.paths.db).unwrap();
    let priv_row = priv_store.session(&priv_sid).unwrap();
    assert_eq!((priv_row.workspace.as_str(), priv_row.share_mode.as_str()), ("frag-team", "private"));
    let queued: i64 = priv_store.conn.query_row("SELECT COUNT(*) FROM outbox WHERE key=?1", [&priv_sid], |r| r.get(0)).unwrap();
    assert_eq!(queued, 0);
    // Contrast: without `private`, a crew in the same folder is shared and queued.
    let shared_runner = crate::crew::runner::Runner::create_with_privacy(
        Store::open(&f.app.ctx.paths.db).unwrap(), &f.app.ctx.paths,
        crate::crew::def::CrewDef::built_in(), &new.name, None, &new.cwd, false,
    ).unwrap();
    let shared_sid = shared_runner.session().to_owned();
    drop(shared_runner);
    let shared_row = priv_store.session(&shared_sid).unwrap();
    assert_eq!((shared_row.workspace.as_str(), shared_row.share_mode.as_str()), ("frag-team", "ro"));
    let shared_queued: i64 = priv_store.conn.query_row("SELECT COUNT(*) FROM outbox WHERE key=?1", [&shared_sid], |r| r.get(0)).unwrap();
    assert_eq!(shared_queued, 1);

    // Teammate's session -> Crew row keeps the exact refusal text (both shared and when private).
    f.app.pending = None;
    seed_remote_session_cache(&f.app.ctx.store, "frag-team", "snap-peer", "Peer work", "alice", vec![
        crate::workspace::RemoteSessionTurn { role: "user".into(), text: "hi".into(), ts: None },
        crate::workspace::RemoteSessionTurn { role: "assistant".into(), text: "hello".into(), ts: None },
    ]);
    f.app.on_key(ch('w'));
    f.app.on_key(code(KeyCode::Enter));
    open_in(&mut f.app, "Crew");
    f.app.on_key(code(KeyCode::Enter));
    let refused = render(&mut f.app, 120, 30);
    assert!(refused.contains("continue a teammate's session with an agent first, then start a crew in it"), "{refused}");
    assert!(f.app.pending.is_none());
    to_field(&mut f.app, super::open_dialog::Focus::Team);
    f.app.on_key(code(KeyCode::Right));
    f.app.on_key(code(KeyCode::Enter));
    let refused_priv = render(&mut f.app, 120, 30);
    assert!(refused_priv.contains("continue a teammate's session with an agent first, then start a crew in it"), "{refused_priv}");
    assert!(f.app.pending.is_none());
}

#[test]
fn teammate_sees_shared_crew_in_list_and_read_only_view() {
    let (mut f, _, _) = login_flow();
    add_remote_ws(&mut f.app, "frag-team", "https://hub.example.com", "ro");
    let rec = crate::workspace::RemoteSessionRecord {
        source_id: None,
        id: "snap-crew-1".into(),
        title: "Add dark mode".into(),
        summary: "crew default: Add dark mode (1 turns)".into(),
        topics: vec![],
        shared_by: "alice".into(),
        agent: "claude".into(),
        version: 1,
        turns: vec![
            crate::workspace::RemoteSessionTurn { role: "user".into(), text: "Add dark mode".into(), ts: None },
            crate::workspace::RemoteSessionTurn { role: "assistant".into(), text: "Done.\n\n- Executor (Codex): done · files: src/theme.rs".into(), ts: None },
        ],
        crew: Some(serde_json::json!({"format": 2, "name": "default", "state": "idle", "roles": [], "jobs": []})),
        tools_included: false,
        updated_at: "2026-12-22T10:00:00Z".into(),
    };
    crate::workspace::cache_remote_session_record(&f.app.ctx.store, "frag-team", &rec).unwrap();
    f.app.on_key(ch('w'));
    let list = render(&mut f.app, 120, 30);
    assert!(list.contains("Add dark mode") && list.contains("@alice"), "{list}");
    f.app.on_key(ch('v'));
    let detail = render(&mut f.app, 120, 30);
    for text in ["Add dark mode", "Executor (Codex): done", "src/theme.rs", "a teammate's session, read-only"] {
        assert!(detail.contains(text), "missing {text}:\n{detail}");
    }
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&f.app.dialog, Some(Dialog::Open(d)) if d.handoff && d.session.is_none() && d.from.is_some()));
}

fn crews_off(f: &mut Fx) {
    crate::config::set_crew(&f.app.ctx.paths, false).unwrap();
    f.app.ctx.cfg.frag.crew = false;
}

const SIZES: [(u16, u16); 4] = [(160, 8), (120, 30), (60, 16), (50, 30)];

/// Nothing in the dialog is a crew or leads to one.
fn no_crew_in_the_dialog(f: &mut Fx) {
    for (w, h) in SIZES {
        let out = render(&mut f.app, w, h);
        assert!(!out.contains("Crew") && !out.contains("Preset") && !out.contains("Mode"), "{w}x{h}:\n{out}");
    }
}

#[test]
fn the_dialog_has_no_crew_row_while_crews_are_off() {
    let (mut f, sid, _) = login_flow();
    crews_off(&mut f);
    for session in [None, Some(sid.as_str())] {
        f.app.open_dialog(session);
        no_crew_in_the_dialog(&mut f);
        // Below the agents comes the message, and no key goes further.
        for _ in 0..6 { f.app.on_key(code(KeyCode::Down)); }
        let Some(Dialog::Open(form)) = &f.app.dialog else { panic!("no dialog") };
        assert!(form.focus == super::open_dialog::Focus::Message && form.sel < form.rows.len(), "{session:?}");
        no_crew_in_the_dialog(&mut f);
        f.app.on_key(code(KeyCode::Esc));
    }
}

#[test]
fn a_crew_session_opens_with_an_agent_while_crews_are_off() {
    let (mut f, sid, _) = crewed();
    crew_does(&mut f.app, &sid, db::State::NeedsYou);
    f.app.reload();
    select(&mut f.app, &sid);
    crews_off(&mut f);
    assert_eq!(f.app.state_word(&sid), "");
    f.app.on_key(code(KeyCode::Enter));
    let Some(Dialog::Open(form)) = &f.app.dialog else { panic!("not the dialog: {:?}", f.app.msg.as_ref().map(|m| &m.text)) };
    assert!(form.sel < form.rows.len());
    no_crew_in_the_dialog(&mut f);
    f.app.on_key(code(KeyCode::Enter));
    f.app.settle();
    assert!(matches!(f.app.screen, Screen::List) && planned(&f.app).session.as_deref() == Some(sid.as_str()), "{}", render(&mut f.app, 120, 30));
    // No other way leads into its window.
    f.app.pending = None;
    f.app.open_crew(&sid);
    assert!(matches!(f.app.screen, Screen::List));
    assert_eq!(f.app.msg.as_ref().unwrap().text, crate::config::CREWS_OFF);
    f.app.show_crew(&sid, false);
    assert!(matches!(f.app.screen, Screen::List));
    assert!(crate::host::crew::find(f.app.hosts.as_ref().unwrap(), &sid).is_none());
}

#[test]
fn a_crew_window_with_an_old_config_makes_no_crew() {
    let (mut f, _, _) = login_flow();
    f.app.open_dialog(None);
    // Another frag turns crews off while this dialog stands.
    crate::config::set_crew(&f.app.ctx.paths, false).unwrap();
    open_in(&mut f.app, "Crew");
    f.app.on_key(code(KeyCode::Enter));
    f.app.settle();
    assert!(f.app.pending.is_none(), "no crew is made");
    let Some(Dialog::Open(form)) = &f.app.dialog else { panic!("no dialog") };
    assert_eq!(form.error.as_deref(), Some(crate::config::CREWS_OFF));
    no_crew_in_the_dialog_but_why(&mut f);
}

fn no_crew_in_the_dialog_but_why(f: &mut Fx) {
    let out = render(&mut f.app, 120, 30);
    assert!(!out.contains("Preset") && out.contains("crews are off"), "{out}");
}

fn switch_row(app: &mut App) {
    open_crew_tab(app);
    for _ in 0..2 { app.on_key(code(KeyCode::Up)); }
    let Some(Dialog::Settings(st)) = &app.dialog else { panic!("expected settings") };
    assert_eq!((st.sel, st.entries[0].name.as_str()), (0, "Crew"));
}

fn switch_word(app: &App) -> String {
    let Some(Dialog::Settings(st)) = &app.dialog else { panic!("expected settings") };
    st.entries[0].detail.clone()
}

#[test]
fn settings_turn_crews_off_and_on() {
    let mut f = fx();
    switch_row(&mut f.app);
    for (w, h) in SIZES {
        let out = render(&mut f.app, w, h);
        assert!(out.lines().any(|line| line.contains("Crew ") && line.contains(" on")) && out.contains("Turn off"), "{w}x{h}:\n{out}");
    }
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(switch_word(&f.app), "off");
    assert!(!crate::config::crews_on(&f.app.ctx.paths).unwrap());
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Turn on") && out.contains("coordinator"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(switch_word(&f.app), "on");
    assert!(crate::config::crews_on(&f.app.ctx.paths).unwrap() && f.app.ctx.cfg.frag.crew);
}

#[test]
fn the_crew_tab_and_its_switch_read_the_file_first() {
    let mut f = fx();
    let paths = f.app.ctx.paths.clone();
    f.app.on_key(ch(','));
    // Another frag turns crews off while the settings stand.
    crate::config::set_crew(&paths, false).unwrap();
    while !matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.tab == crate::settings::Tab::Crew) { f.app.on_key(code(KeyCode::Right)); }
    assert!(matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.sel == 0));
    assert_eq!(switch_word(&f.app), "off");
    // And on again while the tab stands: enter only shows how it is now.
    crate::config::set_crew(&paths, true).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(switch_word(&f.app), "on");
    assert!(crate::config::crews_on(&paths).unwrap());
    // The other way round it turns nothing on.
    crate::config::set_crew(&paths, false).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(switch_word(&f.app), "off");
    assert!(!crate::config::crews_on(&paths).unwrap());
}

#[test]
fn a_click_on_the_crew_tab_starts_where_the_keys_start() {
    for on in [true, false] {
        let mut f = fx();
        f.app.ctx.cfg.frag.crew = !on;
        crate::config::set_crew(&f.app.ctx.paths, on).unwrap();
        f.app.on_key(ch(','));
        let at = locate(&mut f.app, " Crew ");
        click(&mut f.app, at);
        let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!("expected settings") };
        assert_eq!((st.tab, st.sel), (crate::settings::Tab::Crew, usize::from(on)));
        assert_eq!(switch_word(&f.app), if on { "on" } else { "off" });
    }
}

#[test]
#[cfg(target_os = "linux")]
fn the_switch_offers_nothing_while_crews_stop() {
    let (mut f, sid, folder) = crewed();
    let mut child = std::process::Command::new("/usr/bin/sleep").arg("60").spawn().unwrap();
    crew_child(&mut f, &sid, &folder, &child);
    switch_row(&mut f.app);
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(ch('y'));
    for (w, h) in SIZES {
        let out = render(&mut f.app, w, h);
        assert!(out.lines().any(|line| line.contains("Crew ") && line.contains("stopping…")) && !out.contains("Turn on"), "{w}x{h}:\n{out}");
    }
    let reaper = std::thread::spawn(move || child.wait());
    f.app.settle_stops();
    reaper.join().unwrap().unwrap();
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Turn on") && !out.contains("stopping…"), "{out}");
}

/// A crew of this frag whose process is the given child of the test.
fn crew_child(f: &mut Fx, sid: &str, folder: &std::path::Path, child: &std::process::Child) {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
    let start_ticks = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap().parse().unwrap();
    let info = HostInfo { kind: crate::host::HostKind::Crew, pid: child.id() as i32, start_ticks,
        ..crate::running::tests::info("c1", Some(sid), AgentKind::Claude, folder) };
    crate::running::tests::put(f.app.hosts.as_ref().unwrap(), &info);
    f.app.poll_running();
}

#[test]
#[cfg(target_os = "linux")]
fn turning_crews_off_asks_and_stops_the_running_ones() {
    let (mut f, sid, folder) = crewed();
    let mut child = std::process::Command::new("/usr/bin/sleep").arg("60").spawn().unwrap();
    crew_child(&mut f, &sid, &folder, &child);
    switch_row(&mut f.app);
    for no in [code(KeyCode::Esc), ch('n')] {
        f.app.on_key(code(KeyCode::Enter));
        for (w, h) in SIZES {
            let out = render(&mut f.app, w, h);
            assert!(out.contains("stop 1 running crew"), "{w}x{h}:\n{out}");
        }
        f.app.on_key(no);
        assert!(matches!(&f.app.dialog, Some(Dialog::Settings(st)) if st.ask.is_none()));
        assert_eq!(switch_word(&f.app), "on");
        assert!(crate::config::crews_on(&f.app.ctx.paths).unwrap() && child.try_wait().unwrap().is_none());
    }
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(ch('y'));
    let reaper = std::thread::spawn(move || child.wait());
    f.app.settle_stops();
    reaper.join().unwrap().unwrap();
    assert!(!crate::config::crews_on(&f.app.ctx.paths).unwrap() && !f.app.ctx.cfg.frag.crew);
    assert_eq!(f.app.msg.as_ref().unwrap().text, "crews are off");
    assert_eq!(switch_word(&f.app), "off");
}

#[test]
#[cfg(target_os = "linux")]
fn a_crew_that_does_not_stop_leaves_crews_on() {
    let (mut f, sid, folder) = crewed();
    let mut stubborn = std::process::Command::new("/bin/sh")
        .args(["-c", "trap '' TERM; echo ready; while :; do /usr/bin/sleep 1; done"])
        .stdout(std::process::Stdio::piped()).spawn().unwrap();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(stubborn.stdout.take().unwrap()), &mut String::new()).unwrap();
    crew_child(&mut f, &sid, &folder, &stubborn);
    switch_row(&mut f.app);
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(ch('y'));
    f.app.settle_stops();
    let msg = f.app.msg.as_ref().unwrap();
    assert!(msg.err && msg.text.starts_with("crews stay on: ") && msg.text.contains("did not stop"), "{}", msg.text);
    assert!(crate::config::crews_on(&f.app.ctx.paths).unwrap() && f.app.ctx.cfg.frag.crew);
    assert_eq!(switch_word(&f.app), "on");
    let _ = stubborn.kill();
    let _ = stubborn.wait();
}

#[test]
fn an_agent_without_a_sign_in_is_marked_and_not_chosen() {
    let mut f = fx();
    let fake = live_fixture(&mut f);
    f.app.ctx.cfg.frag.agents = AgentKind::ALL.map(|agent| agent.as_str().to_owned()).to_vec();
    fake.set(AgentKind::Claude, Err("not signed in (run `claude auth login`)"));
    fake.set(AgentKind::Agy, Err("HTTP 500"));
    f.app.dialog = Some(Dialog::Usage(Box::new(crate::tui::app::UsageForm::new(&f.app.ctx))));
    settle_live(&mut f.app, 1_000_000);
    f.app.dialog = None;
    f.app.on_key(ch('n'));
    assert_eq!(opener(&f.app), "Codex", "the first one somebody is signed in to");
    open_in(&mut f.app, "Solo");
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("can call Agy") && !out.contains("can call Claude"), "{out}");
    open_in(&mut f.app, "Crew");
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("Codex coordinator, executor, planner, tester · Agy reviewer"), "{out}");
    // The user can choose it, and it asks for the sign-in itself.
    open_in(&mut f.app, "Claude");
    let out = render(&mut f.app, 120, 30);
    assert!(out.contains("not signed in: Claude asks you to · new session"), "{out}");
    f.app.on_key(code(KeyCode::Esc));
    // Signed in meanwhile: the list asks again after a minute.
    fake.set(AgentKind::Claude, Ok(0.1));
    settle_live(&mut f.app, 1_030_000);
    assert!(f.app.live.signed_out(AgentKind::Claude));
    settle_live(&mut f.app, 1_061_000);
    f.app.on_key(ch('n'));
    let Some(Dialog::Open(form)) = &f.app.dialog else { panic!() };
    assert_eq!(form.here.usable, AgentKind::ALL);
}

#[test]
fn without_any_agent_the_list_says_what_to_do() {
    let mut f = fx();
    f.app.ctx.cfg.frag.agents.clear();
    f.app.ctx.store.conn.execute("DELETE FROM sessions", []).unwrap();
    f.app.reload();
    for (w, h) in [(120, 30), (60, 16), (50, 30), (160, 8)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("No agent is here yet"), "{out}");
        if h > 8 { assert!(out.contains("Claude Code") && out.contains("codex login") && out.contains("One is enough"), "{out}"); }
    }
    f.app.on_key(ch('n'));
    assert!(render(&mut f.app, 120, 30).contains("no agent is here: install"));
}
