//! Render tests (ratatui TestBackend) and key-handling state tests over an in-memory store.

use super::app::*;
use super::ui;
use crate::cli::Ctx;
use crate::config::{Config, Paths};
use crate::model::{AgentKind, ItemKind, ParsedItem, SegmentMeta, ToolCall, ToolOutput};
use crate::store::{SearchHit, SegmentUpsert, Store};
use crate::transfer_run::{self, Event as JobEvent, Step, TransferSpec};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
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
    // Codex took the session over from Claude: the transfer gave it Claude's items.
    let held: HashMap<String, i64> = store.segment_marks(&sb).unwrap().into_iter().filter(|(g, _)| *g == b).collect();
    store.set_covers(&c, &held).unwrap();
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
    assert!(out.contains("Session") && out.contains("Tokens") && out.contains("Last active"), "{out}");
    assert!(out.contains("Fix the pelican bug") && out.contains("Write docs"), "{out}");
    assert!(out.contains("CL CX"), "agents of a session: {out}");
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
fn enter_sets_pending_resume() {
    let mut f = fx();
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&f.app.pending, Some(Pending::Resume { sid }) if *sid == f.claude_sid));
}

#[test]
fn enter_on_mixed_session_asks_where_to_continue() {
    let mut f = fx();
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.mixed_sid).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
    let Some(Dialog::Continue(c)) = &f.app.dialog else { panic!("continue dialog") };
    let opts: Vec<(AgentKind, i64, i64)> = c.opts.iter().map(|o| (o.agent, o.prompts, o.replies)).collect();
    // Codex holds everything; Claude misses Codex's prompt.
    assert_eq!(opts, vec![(AgentKind::Codex, 0, 0), (AgentKind::Claude, 1, 0)]);
    let out = render(&mut f.app, 110, 24);
    assert!(out.contains("Continue in") && out.contains("up to date · resumes its session"), "{out}");
    assert!(out.contains("1 prompt behind · catches up in a new Claude session") && out.contains("gets #1–#2 verbatim"), "{out}");
    // The agent the session went on in last is preselected and resumes its segment.
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&f.app.pending, Some(Pending::ResumeSegment { sid, .. }) if *sid == f.mixed_sid));
    // The other one catches up through a transfer with its own model: the progress dialog
    // prepares it (here at once), and enter opens it.
    f.app.pending = None;
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(code(KeyCode::Down));
    f.app.on_key(code(KeyCode::Enter));
    let Some(Dialog::Progress(p)) = &f.app.dialog else { panic!("progress dialog") };
    let RunPhase::Ready(r) = &p.phase else { panic!("ready") };
    assert_eq!((r.sid.as_str(), r.target, r.model.as_str()), (f.mixed_sid.as_str(), AgentKind::Claude, "m-1"));
    assert!(f.app.pending.is_none(), "nothing runs before enter");
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&f.app.pending, Some(Pending::Launch(r)) if r.target == AgentKind::Claude));
    assert!(f.app.dialog.is_none());
}

#[test]
fn continue_resumes_an_up_to_date_segment() {
    let mut f = fx();
    // An empty Codex segment after the Claude one: Claude misses nothing.
    let a = f.app.ctx.store.session_segments(&f.claude_sid).unwrap()[0].id.clone();
    let c = seg(&f.app.ctx.store, AgentKind::Codex, "c2", "/nonexistent/c2.jsonl", "/work/alpha", "empty", vec![]);
    f.app.ctx.store.attach_segment(&c, &f.claude_sid).unwrap();
    f.app.reload();
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 110, 24);
    assert!(out.contains("up to date · resumes its session"), "{out}");
    f.app.on_key(code(KeyCode::Down));
    f.app.on_key(code(KeyCode::Enter));
    match &f.app.pending {
        Some(Pending::ResumeSegment { sid, seg_id }) => assert_eq!((sid, seg_id), (&f.claude_sid, &a)),
        other => panic!("expected ResumeSegment, got {other:?}"),
    }
    // What the launch does first: the resumed segment becomes the last one.
    f.app.ctx.store.attach_segment(&a, &f.claude_sid).unwrap();
    let order: Vec<AgentKind> = f.app.ctx.store.session_segments(&f.claude_sid).unwrap().iter().map(|s| s.agent).collect();
    assert_eq!(order, vec![AgentKind::Codex, AgentKind::Claude]);
}

#[test]
fn a_copy_that_went_on_after_a_transfer_is_never_resumed_stale() {
    // The user's own Claude went on after frag had transferred the session to Codex and back
    // to Claude: the copy brought up to date holds a reply the Claude transfer never got.
    let mut f = fx();
    {
        let st = &f.app.ctx.store;
        let orig = st.session_segments(&f.claude_sid).unwrap()[0].id.clone();
        let marks = st.segment_marks(&f.claude_sid).unwrap();
        let cx = seg(st, AgentKind::Codex, "cx", "/nonexistent/cx.jsonl", "/work/alpha", "codex part", vec![item("1", ItemKind::User, "what is it about", true), item("2", ItemKind::Assistant, "pelicans", false)]);
        st.attach_segment(&cx, &f.claude_sid).unwrap();
        st.set_covers(&cx, &HashMap::from([(orig.clone(), marks[&orig])])).unwrap();
        let t = seg(st, AgentKind::Claude, "t", "/nonexistent/t.jsonl", "/work/alpha", "back in claude", vec![]);
        st.attach_segment(&t, &f.claude_sid).unwrap();
        st.set_covers(&t, &st.segment_marks(&f.claude_sid).unwrap()).unwrap();
        st.insert_items(&orig, &[item("6", ItemKind::Assistant, "and one more thing", false)]).unwrap();
        st.refresh_segment_stats(&orig).unwrap();
    }
    f.app.reload();
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    let Some(Dialog::Continue(c)) = &f.app.dialog else { panic!("continue dialog") };
    // No segment holds everything: Claude's transfer misses the late reply, and so does Codex.
    let opts: Vec<(AgentKind, i64, i64)> = c.opts.iter().map(|o| (o.agent, o.prompts, o.replies)).collect();
    assert_eq!(opts, vec![(AgentKind::Claude, 0, 1), (AgentKind::Codex, 0, 1)]);
    let out = render(&mut f.app, 110, 24);
    assert!(out.contains("1 reply behind · catches up in a new Claude session") && !out.contains("up to date"), "{out}");
    // Claude catches up with everything instead of resuming the stale transfer.
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
    let Some(Dialog::Progress(p)) = &f.app.dialog else { panic!("progress dialog") };
    let RunPhase::Ready(r) = &p.phase else { panic!("ready") };
    assert_eq!(r.target, AgentKind::Claude);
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
    // enter continues the match's session: it is in both agents, so frag asks where; esc goes
    // back to the search.
    f.app.on_key(code(KeyCode::Enter));
    let Some(Dialog::Continue(c)) = &f.app.dialog else { panic!("continue dialog") };
    assert_eq!(c.sid, f.mixed_sid);
    f.app.on_key(code(KeyCode::Esc));
    assert!(f.app.dialog.is_none() && f.app.search.is_some());
    // tab opens the details at that prompt.
    f.app.on_key(code(KeyCode::Tab));
    assert!(f.app.search.is_none());
    let Screen::Detail(d) = &f.app.screen else { panic!("detail expected") };
    assert_eq!(d.session.id, f.mixed_sid);
    // esc goes back to the search, query and selection kept.
    f.app.on_key(code(KeyCode::Esc));
    assert!(matches!(f.app.screen, Screen::List));
    assert_eq!(f.app.search.as_ref().map(|s| s.query.as_str()), Some("docs"));
}

#[test]
fn enter_on_a_match_of_a_single_agent_session_resumes_it() {
    let mut f = fx();
    f.app.on_key(ch('/'));
    type_str(&mut f.app, "pelican");
    f.app.on_key(code(KeyCode::Enter));
    assert!(matches!(&f.app.pending, Some(Pending::Resume { sid }) if *sid == f.claude_sid));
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
fn new_dialog_renders_and_starts() {
    let mut f = fx();
    f.app.on_key(ch('n'));
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("New session") && out.contains("Agent") && out.contains("Folder") && out.contains("Title"), "{out}");
    assert!(!out.contains("Model") && !out.contains("Effort"), "{out}");
    // Change agent, go to cwd, set an existing dir, then a title.
    f.app.on_key(code(KeyCode::Right));
    let Some(Dialog::New(n)) = &f.app.dialog else { panic!() };
    assert_eq!(n.agent, AgentKind::Codex);
    f.app.on_key(code(KeyCode::Tab));
    for _ in 0..20 {
        f.app.on_key(code(KeyCode::Backspace));
    }
    let d = f.dir.path().to_string_lossy().into_owned();
    type_str(&mut f.app, &d);
    f.app.on_key(code(KeyCode::Tab));
    type_str(&mut f.app, "My title");
    f.app.on_key(code(KeyCode::Enter));
    match &f.app.pending {
        Some(Pending::New { agent, cwd, title }) => {
            assert_eq!(*agent, AgentKind::Codex);
            assert_eq!(cwd, &f.dir.path().canonicalize().unwrap());
            assert_eq!(title.as_deref(), Some("My title"));
        }
        other => panic!("expected New, got {other:?}"),
    }
}

/// Opens the new-session dialog with `folder` typed into the Folder field.
fn new_with_folder(f: &mut Fx, folder: &str) {
    f.app.on_key(ch('n'));
    f.app.on_key(code(KeyCode::Tab));
    for _ in 0..40 {
        f.app.on_key(code(KeyCode::Backspace));
    }
    type_str(&mut f.app, folder);
}

#[test]
fn new_dialog_asks_before_creating_a_missing_folder() {
    let mut f = fx();
    let missing = f.dir.path().join("new/sub");
    new_with_folder(&mut f, &missing.to_string_lossy());
    let out = render(&mut f.app, 110, 24);
    assert!(out.contains("✗ does not exist"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    let out = render(&mut f.app, 110, 24);
    assert!(out.contains("does not exist. Create it?") && f.app.pending.is_none(), "{out}");
    // n goes back without creating anything; the form stays.
    f.app.on_key(ch('n'));
    assert!(!missing.exists() && f.app.pending.is_none());
    let Some(Dialog::New(n)) = &f.app.dialog else { panic!("dialog kept open") };
    assert!(!n.create);
    // y creates the folder and starts.
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(ch('y'));
    assert!(missing.is_dir());
    assert!(matches!(&f.app.pending, Some(Pending::New { cwd, .. }) if *cwd == missing.canonicalize().unwrap()));
}

#[test]
fn new_dialog_marks_folder_state() {
    let mut f = fx();
    let dir = f.dir.path().to_string_lossy().into_owned();
    new_with_folder(&mut f, &dir);
    let out = render(&mut f.app, 110, 24);
    assert!(out.contains("▏ ✓"), "{out}");
    // A file is no folder.
    let file = f.dir.path().join("a-file");
    std::fs::write(&file, "x").unwrap();
    f.app.on_key(code(KeyCode::Esc));
    new_with_folder(&mut f, &file.to_string_lossy());
    let out = render(&mut f.app, 110, 24);
    assert!(out.contains("✗ not a folder"), "{out}");
    f.app.on_key(code(KeyCode::Enter));
    let Some(Dialog::New(n)) = &f.app.dialog else { panic!("dialog kept open") };
    assert!(n.error.as_deref().unwrap_or("").contains("not a folder") && f.app.pending.is_none());
    assert_eq!(folder_state(f.dir.path(), "~/a-file"), FolderState::NotDir);
    assert_eq!(folder_state(f.dir.path(), " "), FolderState::Empty);
}

#[test]
fn transfer_dialog_preview_and_budget_edit() {
    let mut f = fx();
    let idx = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.sel = idx;
    f.app.on_key(ch('t'));
    let out = render(&mut f.app, 110, 30);
    assert!(out.contains("Continue in another agent") && out.contains("What Codex gets") && out.contains("Mode"), "{out}");
    assert!(out.contains("Plan") && out.contains("verbatim") && out.contains("Window"), "{out}");
    assert!(out.contains("from config"), "{out}");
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
    assert!(out.contains("6000 tokens") && out.contains("override"), "{out}");
    // Change the mode on the mode field (native -> seeded -> native), then confirm.
    f.app.on_key(code(KeyCode::Tab));
    f.app.on_key(code(KeyCode::Right));
    let Some(Dialog::Transfer(t)) = &f.app.dialog else { panic!() };
    assert_eq!(t.mode.cur(), "seeded");
    f.app.on_key(code(KeyCode::Left));
    let Some(Dialog::Transfer(t)) = &f.app.dialog else { panic!() };
    assert_eq!(t.mode.cur(), "native");
    f.app.on_key(code(KeyCode::Enter));
    // The progress dialog: every step done, the bar full, then enter opens Codex.
    let Some(Dialog::Progress(p)) = &f.app.dialog else { panic!("progress dialog") };
    let RunPhase::Ready(r) = &p.phase else { panic!("ready") };
    assert_eq!((r.target, r.mode.as_str(), r.budget), (AgentKind::Codex, "native", 6000));
    assert!(p.steps.iter().all(|s| s.state == StepState::Done));
    let out = render(&mut f.app, 110, 30);
    for want in ["Transfer to Codex", "Claude → Codex", "Index transcripts", "Plan", "not needed, everything fits", "Build handoff", "✓ Ready", "100 %", "████", "enter Open in Codex", "esc Back to the transfer dialog"] {
        assert!(out.contains(want), "{want}: {out}");
    }
    assert!(out.contains("Nothing is written yet: the Codex session file is created when you open it."), "{out}");
    // esc goes back to the transfer dialog with its settings.
    f.app.on_key(code(KeyCode::Esc));
    let Some(Dialog::Transfer(t)) = &f.app.dialog else { panic!("back in the transfer dialog") };
    assert_eq!(t.cap, Some(6000));
    assert!(f.app.pending.is_none());
    f.app.on_key(code(KeyCode::Enter));
    f.app.on_key(code(KeyCode::Enter));
    match &f.app.pending {
        Some(Pending::Launch(r)) => assert_eq!((r.target, r.mode.as_str()), (AgentKind::Codex, "native")),
        other => panic!("expected Launch, got {other:?}"),
    }
}

#[test]
fn prepare_reports_each_step_and_stops_on_cancel() {
    let f = fx();
    let spec = TransferSpec { sid: f.claude_sid.clone(), target: AgentKind::Codex, model: None, effort: None, mode: None, cap: None };
    let mut events = Vec::new();
    let r = transfer_run::prepare_transfer(&f.app.ctx, &spec, &mut |e| events.push(e), &AtomicBool::new(false)).unwrap();
    let done: Vec<Step> = events.iter().filter_map(|e| if let JobEvent::Done { step, .. } = e { Some(*step) } else { None }).collect();
    assert_eq!(done, Step::ALL.to_vec());
    assert!(events.contains(&JobEvent::Done { step: Step::Summary, detail: "not needed, everything fits the budget".into() }));
    assert_eq!(r.mode, "native");
    assert!(r.doc.messages.len() >= 2 && r.tokens > 0);
    // A set cancel flag stops before indexing; nothing is planned or written.
    let mut events = Vec::new();
    let e = transfer_run::prepare_transfer(&f.app.ctx, &spec, &mut |e| events.push(e), &AtomicBool::new(true)).unwrap_err();
    assert!(e.is::<crate::summary::Cancelled>(), "{e:#}");
    assert_eq!(events.len(), 1, "{events:?}");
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
    let out = render(&mut f.app, 100, 24);
    assert!(out.contains("Keys") && out.contains("enter continues, tab shows details"), "{out}");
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
    // Agent, then Folder (A to Z), then Prompts (largest first).
    f.app.on_key(ch('s'));
    assert_eq!(f.app.sort.col, SortCol::Agent);
    assert_eq!(titles(&f.app), vec!["Fix the pelican bug", "Write docs"], "Claude before Claude, Codex");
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
        assert!(!out.contains("Tokens") && !out.contains("d Delete") && out.contains("Folder"), "{out}");
        assert!(out.lines().any(|line| line.contains("Write docs") && line.contains('…') && line.contains("billing")), "{out}");
    }
}

#[test]
fn new_dialog_uses_remembered_defaults_and_wraps_fields() {
    let mut f = fx();
    f.app.ctx.cfg.apply_last_used(&f.app.ctx.store, &f.app.ctx.paths);
    f.app.on_key(ch('n'));
    // 3 fields: Agent (0) -> Folder (1) -> Title (2) -> Agent (0).
    for _ in 0..NewForm::FIELDS {
        f.app.on_key(code(KeyCode::Tab));
    }
    let Some(Dialog::New(n)) = &f.app.dialog else { panic!() };
    assert_eq!(n.field, 0);
    f.app.on_key(code(KeyCode::Right));
    let Some(Dialog::New(n)) = &f.app.dialog else { panic!() };
    assert_eq!(n.agent, AgentKind::Codex);

    let (_sid, spec) = crate::cli::new_spec(&f.app.ctx, n.agent, None, None, f.dir.path().to_path_buf(), Some("Demo"), None).unwrap();
    assert_eq!((spec.model.as_deref(), spec.effort.as_deref()), (Some("m-1"), Some("low")));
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
fn session_list_fits_all_agent_codes() {
    let mut f = fx();
    let st = &f.app.ctx.store;
    for (agent, id) in [(AgentKind::Agy, "ag"), (AgentKind::Claude, "cl")] {
        let segment = seg(st, agent, id, id, "/work/beta", "Write docs", vec![]);
        st.attach_segment(&segment, &f.mixed_sid).unwrap();
    }
    f.app.refresh();
    f.app.sort = Sort { col: SortCol::Agent, desc: false };
    for width in [60, 120] {
        let out = render(&mut f.app, width, 16);
        assert!(out.contains("Agent ▲") && out.contains("CL CX AG"), "{out}");
    }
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
    let want = ["Session ▲", "Agent ▲", "Folder ▲", "▼ Turns", "▼ Tokens", "Last active ▼"];
    for (i, w) in want.iter().enumerate() {
        f.app.on_key(ch('s'));
        let h = header(&mut f.app, 120);
        assert!(h.contains(w), "column {i}: {h}");
        // The other names stay whole.
        for name in ["Session", "Agent", "Folder", "Turns", "Tokens", "Last active"] {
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
fn esc_wins_over_a_queued_ready_and_a_lost_job_fails() {
    let mut f = fx();
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.mixed_sid).unwrap();
    for k in [KeyCode::Enter, KeyCode::Down, KeyCode::Enter] {
        f.app.on_key(code(k));
    }
    let Some(Dialog::Progress(p)) = &mut f.app.dialog else { panic!("progress dialog") };
    p.cancel_with_ready_queued();
    assert!(matches!(p.phase, RunPhase::Cancelled), "a cancelled run cannot be opened");
    p.lose_the_job();
    assert!(matches!(&p.phase, RunPhase::Failed(e) if e.contains("stopped unexpectedly")));
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
}

#[test]
fn an_empty_continue_picker_does_not_panic() {
    let mut f = fx();
    f.app.dialog = Some(Dialog::Continue(ContinueForm { sid: f.mixed_sid.clone(), title: "gone".into(), opts: vec![], sel: 0 }));
    f.app.on_key(code(KeyCode::Enter));
    assert!(f.app.pending.is_none());
}

#[test]
fn narrow_dialogs_keep_their_fields_and_keys() {
    let mut f = fx();
    f.app.on_key(ch('n'));
    let out = render(&mut f.app, 50, 24);
    for want in ["Agent", "Folder", "Title", "Start"] {
        assert!(out.contains(want), "{want}:\n{out}");
    }
    assert!(!out.contains("Model") && !out.contains("Effort"), "{out}");
    // The transfer dialog on a short screen keeps its fields; the preview gives way.
    f.app.dialog = None;
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.claude_sid).unwrap();
    f.app.on_key(ch('t'));
    let out = render(&mut f.app, 60, 16);
    for want in ["Agent", "Mode", "Budget", "enter Transfer"] {
        assert!(out.contains(want), "{want}:\n{out}");
    }
    assert!(!out.contains("Model") && !out.contains("Effort"), "transfer hides model/effort:\n{out}");
    // A short screen: the transfer is ready and enter is still shown.
    f.app.dialog = None;
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.mixed_sid).unwrap();
    for k in [KeyCode::Enter, KeyCode::Down, KeyCode::Enter] {
        f.app.on_key(code(k));
    }
    let out = render(&mut f.app, 60, 10);
    assert!(out.contains("Ready") && out.contains("enter") && out.contains("Open in Claude"), "{out}");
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
    for _ in 0..4 {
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
fn a_short_strip_lists_sessions_and_dialogs_keep_their_keys() {
    let mut f = fx();
    // A terminal docked as a strip: tabs, column names, both sessions and the keys in 6 rows.
    let out = render(&mut f.app, 160, 6);
    assert!(out.contains("Session") && out.contains("Fix the pelican bug") && out.contains("Write docs"), "{out}");
    assert!(out.contains("1–2 of 2") && out.contains("q Quit"), "{out}");
    // The continue dialog wraps instead of cutting, and its keys stay on screen.
    f.app.sel = f.app.sessions.iter().position(|s| s.id == f.mixed_sid).unwrap();
    f.app.on_key(code(KeyCode::Enter));
    for (w, h) in [(160u16, 8u16), (40, 24), (40, 10)] {
        let out = render(&mut f.app, w, h);
        assert!(out.contains("esc Cancel") || out.contains("esc"), "{w}x{h}:\n{out}");
        assert!(!out.contains('…'), "{w}x{h}: nothing cut:\n{out}");
    }
    let out = render(&mut f.app, 40, 24);
    assert!(out.contains("catches up in a new") && out.contains("Claude session"), "{out}");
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
fn agy_transfer_upgrades_old_seeded_history() {
    let mut fx = fx();
    let app = &mut fx.app;
    let store = &app.ctx.store;
    app.ctx.cfg.frag.agents.push("agy".into());
    crate::adapters::agy::catalog::save(
        &app.ctx.paths.agy_root(),
        "gemini-4-hydrogen-low\tGemini 4 Hydrogen (Low)\ngemini-4-hydrogen-high\tGemini 4 Hydrogen (High)\n",
    ).unwrap();
    let handoff = seg(store, AgentKind::Agy, "seeded-agy", "/seeded-agy.db", "/work/alpha", "Agy handoff", vec![
        item("0", ItemKind::Injected, "This is a continuation of frag session test", false),
        item("1", ItemKind::Assistant, "Ready to continue", false),
    ]);
    store.attach_segment(&handoff, &fx.claude_sid).unwrap();
    store.set_covers(&handoff, &store.segment_marks(&fx.claude_sid).unwrap()).unwrap();
    app.reload();
    app.sel = app.sessions.iter().position(|row| row.id == fx.claude_sid).unwrap();
    app.on_key(KeyEvent::from(KeyCode::Char('t')));
    app.on_key(KeyEvent::from(KeyCode::Left)); // The picker starts on Claude, next after Agy.
    let Some(Dialog::Transfer(form)) = &app.dialog else { panic!("missing transfer dialog") };
    assert_eq!(form.target, AgentKind::Agy);
    assert_eq!(form.mode.items, ["native", "seeded"]);
    assert_eq!(form.preview.as_ref().unwrap().mode, "native");
    app.on_key(KeyEvent::from(KeyCode::Enter));
    assert!(matches!(app.dialog, Some(Dialog::Progress(_))));
    assert!(app.pending.is_none(), "seeded history must be re-transferred instead of resuming");
}

#[test]
fn last_used_model_and_effort_preselect_unless_pinned() {
    let mut f = fx();
    let mut cfg = Config::default();
    // Fixture segments record model `m-1`, effort `low`.
    cfg.apply_last_used(&f.app.ctx.store, &f.app.ctx.paths);
    assert_eq!((cfg.agents.codex.default_model.as_str(), cfg.agents.codex.default_effort.as_str()), ("m-1", "low"));
    assert_eq!(cfg.agents.claude.default_model, "m-1");
    cfg.agents.claude.pinned_effort = true;
    cfg.agents.claude.default_effort = "max".into();
    cfg.apply_last_used(&f.app.ctx.store, &f.app.ctx.paths);
    assert_eq!(cfg.agents.claude.default_effort, "max");
    f.app.ctx.cfg = cfg;
    let list = vec![crate::adapters::ModelInfo::named("opus"), crate::adapters::ModelInfo::named("sonnet")];
    assert_eq!(super::app::find_model(&list, "claude-sonnet-5-5", "low"), Some(1));
    let agy = vec![crate::adapters::ModelInfo::named("gemini-4-hydrogen")];
    assert_eq!(super::app::find_model(&agy, "gemini-4-hydrogen-low", "low"), Some(0));
}

#[test]
fn resume_keeps_the_segments_own_model_and_effort() {
    let f = fx();
    let sid = f.app.sessions[0].id.clone();
    let seg = f.app.ctx.store.session_segments(&sid).unwrap().pop().unwrap();
    let spec = crate::cli::resume_spec(&sid, &seg, None, None, None);
    assert_eq!((spec.model.as_deref(), spec.effort.as_deref()), (Some("m-1"), Some("low")));
    let spec = crate::cli::resume_spec(&sid, &seg, Some("x".into()), Some("high".into()), None);
    assert_eq!((spec.model.as_deref(), spec.effort.as_deref()), (Some("x"), Some("high")));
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
