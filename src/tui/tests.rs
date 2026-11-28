//! Render tests (ratatui TestBackend) and key-handling state tests over an in-memory store.

use super::app::*;
use super::ui;
use crate::cli::Ctx;
use crate::config::{Config, Paths};
use crate::model::{AgentKind, ItemKind, ParsedItem, SegmentMeta, ToolCall, ToolOutput};
use crate::store::{SegmentUpsert, Store};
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
    let a = seg(
        &store,
        AgentKind::Claude,
        "a1",
        &dir.path().join("a1.jsonl").to_string_lossy(),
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

fn render(app: &mut App, w: u16, h: u16) -> String {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| ui::draw(f, app)).unwrap();
    let b = t.backend().buffer();
    (0..h).map(|y| (0..w).map(|x| b[(x, y)].symbol().to_string()).collect::<String>()).collect::<Vec<_>>().join("\n")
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
    assert!(out.contains("status") && out.contains("last activity"), "{out}");
    assert!(out.contains("Fix the pelican bug") && out.contains("Write docs"), "{out}");
    assert!(out.contains("C→X"), "agent chain: {out}");
    assert!(out.contains("tok") && out.contains("/work/beta"), "{out}");
    assert!(out.contains("2 session(s)"), "{out}");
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
fn enter_sets_pending_resume() {
    let mut f = fx();
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&f.app.pending, Some(Pending::Resume { sid }) if *sid == f.app.sessions[0].id));
}

#[test]
fn detail_renders_dialog_and_tool_outputs() {
    let mut f = fx();
    let idx = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.sel = idx;
    f.app.on_key(ch('v'));
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("t1 user:") && out.contains("find the pelican bug"), "{out}");
    assert!(out.contains("t1 claude:") && out.contains("looking at it now"), "{out}");
    assert!(out.contains("[t1 Bash ls]"), "marker: {out}");
    assert!(out.contains("1. claude m-1 effort low"), "segment chain: {out}");
    assert!(out.contains("size: dialog"), "{out}");
    assert!(!out.contains("Cargo.toml"), "outputs hidden by default: {out}");
    f.app.on_key(ch('o'));
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("Cargo.toml"), "outputs shown after o: {out}");
    f.app.on_key(code(KeyCode::Esc));
    assert!(matches!(f.app.screen, Screen::List));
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
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.search.is_none());
    let Screen::Detail(d) = &f.app.screen else { panic!("detail expected") };
    assert_eq!(d.session.id, f.mixed_sid);
}

#[test]
fn search_hit_in_second_segment_uses_session_turn() {
    let mut f = fx();
    f.app.on_key(ch('/'));
    type_str(&mut f.app, "continue");
    f.app.on_key(code(KeyCode::Enter));
    render(&mut f.app, 100, 12);
    let Screen::Detail(d) = &f.app.screen else { panic!() };
    // Codex segment follows the one-turn Claude segment: session turn 2.
    assert!(d.lines.iter().any(|l| l.text == "t2 user:"));
}

#[test]
fn new_dialog_renders_and_starts() {
    let mut f = fx();
    f.app.on_key(ch('n'));
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("new session") && out.contains("agent") && out.contains("model") && out.contains("effort") && out.contains("cwd") && out.contains("title"), "{out}");
    // Change agent, go to cwd, set an existing dir, then a title.
    f.app.on_key(code(KeyCode::Right));
    let Some(Dialog::New(n)) = &f.app.dialog else { panic!() };
    assert_eq!(n.agent, AgentKind::Codex);
    assert!(n.effort.items.contains(&"minimal".to_string()));
    for _ in 0..3 {
        f.app.on_key(code(KeyCode::Tab));
    }
    for _ in 0..20 {
        f.app.on_key(code(KeyCode::Backspace));
    }
    let d = f.dir.path().to_string_lossy().into_owned();
    type_str(&mut f.app, &d);
    f.app.on_key(code(KeyCode::Tab));
    type_str(&mut f.app, "My title");
    f.app.on_key(code(KeyCode::Enter));
    match &f.app.pending {
        Some(Pending::New { agent, cwd, title, .. }) => {
            assert_eq!(*agent, AgentKind::Codex);
            assert_eq!(cwd, &f.dir.path().canonicalize().unwrap());
            assert_eq!(title.as_deref(), Some("My title"));
        }
        other => panic!("expected New, got {other:?}"),
    }
}

#[test]
fn new_dialog_rejects_bad_cwd() {
    let mut f = fx();
    f.app.on_key(ch('n'));
    for _ in 0..3 {
        f.app.on_key(code(KeyCode::Tab));
    }
    type_str(&mut f.app, "/definitely/not/here");
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
    let Some(Dialog::New(n)) = &f.app.dialog else { panic!("dialog kept open") };
    assert!(n.error.is_some());
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("No such file"), "{out}");
    f.app.on_key(code(KeyCode::Esc));
    assert!(f.app.dialog.is_none());
}

#[test]
fn transfer_dialog_preview_and_budget_edit() {
    let mut f = fx();
    let idx = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.sel = idx;
    f.app.on_key(ch('t'));
    let out = render(&mut f.app, 110, 30);
    assert!(out.contains("transfer") && out.contains("codex") && out.contains("mode") && out.contains("plan:") && out.contains("window"), "{out}");
    assert!(out.contains("config max_tokens"), "{out}");
    // Edit the budget cap.
    f.app.on_key(ch('e'));
    for _ in 0..10 {
        f.app.on_key(code(KeyCode::Backspace));
    }
    type_str(&mut f.app, "6000");
    f.app.on_key(code(KeyCode::Enter));
    let Some(Dialog::Transfer(t)) = &f.app.dialog else { panic!() };
    assert_eq!(t.cap, Some(6000));
    assert_eq!(t.preview.as_ref().unwrap().budget, 6000);
    let out = render(&mut f.app, 110, 30);
    assert!(out.contains("6000 (override)"), "{out}");
    // Change the mode on the mode field, then confirm.
    for _ in 0..3 {
        f.app.on_key(code(KeyCode::Tab));
    }
    f.app.on_key(code(KeyCode::Right));
    let Some(Dialog::Transfer(t)) = &f.app.dialog else { panic!() };
    assert_eq!(t.mode.cur(), "native");
    f.app.on_key(code(KeyCode::Enter));
    match &f.app.pending {
        Some(Pending::Transfer { target, mode, cap, .. }) => {
            assert_eq!(*target, AgentKind::Codex);
            assert_eq!(mode, "native");
            assert_eq!(*cap, Some(6000));
        }
        other => panic!("expected Transfer, got {other:?}"),
    }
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
fn native_delete_requires_typing_yes() {
    let mut f = fx();
    let idx = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.sel = idx;
    let file = f.dir.path().join("a1.jsonl");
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
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("help") && out.contains("live full-text search"), "{out}");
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
    assert!(out.contains("no sessions in this view"), "{out}");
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
