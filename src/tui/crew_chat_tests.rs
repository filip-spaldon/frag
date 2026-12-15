use super::*;
use chrono::{Local, TimeZone};
use ratatui::{Terminal, backend::TestBackend};
use serde_json::json;

struct Fixture(Chat);

impl Fixture {
    fn new() -> Self {
        Self(Chat { cwd: "/home/user/crew".into(), home: "/home/user".into(), ..Chat::default() })
    }

    fn add(&mut self, kind: &str, role: Option<Role>, parent: Option<i64>, text: &str, payload: Value) -> i64 {
        let id = self.0.cursor + 1;
        let task_id = parent.and_then(|id| self.0.turns.get(&id)).and_then(|turn| turn.task_id);
        let ts = Local.with_ymd_and_hms(2026, 12, 12, 14, 12, 0).unwrap().timestamp_millis();
        self.0.push(Event { id, ts, kind: kind.into(), role, task_id, parent_id: parent, text: text.into(), payload }, Value::Null);
        id
    }

    fn turn(&mut self, role: Role, agent: &str, model: &str, effort: &str, attempt: i64) -> i64 {
        self.add("turn", Some(role), None, "", json!({"agent":agent,"model":model,"effort":effort,"task_ord":2,"try":attempt}));
        self.0.turns.get_mut(&self.0.cursor).unwrap().task_id = Some(42);
        self.0.cursor
    }

    fn in_turn(&mut self, turn: i64, kind: &str, text: &str, payload: Value) -> i64 {
        self.add(kind, self.0.turns[&turn].role, Some(turn), text, payload)
    }

    fn handoff(&mut self, turn: i64, name: &str, args: Value) {
        let turn = &self.0.turns[&turn];
        self.0.push(Event { id: self.0.cursor + 1, ts: turn.ts, kind: "handoff".into(), role: turn.role,
            task_id: turn.task_id, parent_id: Some(turn.id), text: name.into(), payload: Value::Null }, args);
    }

    fn open_group(&mut self, id: i64) {
        self.0.open_groups.insert(id);
        self.0.invalidate();
    }

    fn render(&self, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| self.0.draw(frame, frame.area(), false)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height).map(|y| {
            let line = (0..width).map(|x| buffer[(x, y)].symbol()).collect::<String>();
            line.trim_end().to_owned()
        }).collect::<Vec<_>>().join("\n").trim_end().to_owned()
    }
}

/// The text inside the cards of a rendered Chat, after checking their frames.
fn inside(view: &str, width: usize) -> String {
    view.lines().filter_map(|line| {
        let Some(first) = line.chars().next().filter(|c| "╭│╰".contains(*c)) else { return Some(line.to_owned()) };
        assert_eq!(display_width(line), width, "{line}");
        assert!(line.ends_with(match first { '╭' => '╮', '│' => '│', _ => '╯' }), "{line}");
        let text = line[first.len_utf8()..line.len() - first.len_utf8()].to_owned();
        match first {
            '╭' => Some(text.replace('─', " ")),
            '│' => Some(text.trim_end().to_owned()),
            _ => None,
        }
    }).collect::<Vec<_>>().join("\n")
}

fn header(label: &str, width: usize) -> String {
    format!("▾ {label}{}14:12", " ".repeat(width - display_width(label) - 9))
}

#[test]
fn tester_failure_and_second_try_at_108_and_50_columns() {
    let mut fx = Fixture::new();
    let tester = fx.turn(Role::Tester, "claude", "claude-sonnet-5-5", "medium", 1);
    let bash = fx.in_turn(tester, "tool_start", r#"{"command":"cargo test --offline --quiet"}"#, json!({"name":"Bash"}));
    fx.add("tool_result", Some(Role::Tester), Some(bash), "test result: FAILED. 37 passed; 1 failed; 0 ignored",
        json!({"ok":false}));
    fx.handoff(tester, "crew_test", json!({"result":"fail","evidence":"an empty store prints nothing"}));
    let coordinator = fx.turn(Role::Coordinator, "claude", "claude-haiku-5-5", "low", 1);
    fx.in_turn(coordinator, "task_dispatched", "", json!({"task_ord":2,"try":2}));
    let executor = fx.turn(Role::Executor, "codex", "gpt-6.2-sol", "medium", 2);
    let cmd = fx.in_turn(executor, "tool_start", r#"/usr/bin/bash -lc "cargo test --offline --quiet""#, json!({"name":"commandExecution"}));
    fx.add("tool_result", Some(Role::Executor), Some(cmd), "test result: ok. 38 passed; 0 failed", json!({"ok":true,"exit_code":0}));

    let wide = inside(&fx.render(108, 14), 108);
    assert_eq!(wide, [
        &header("Tester  claude-sonnet-5-5 · medium · task 2", 108),
        "  ▸ Bash            cargo test --offline --quiet   ✗ 1 failed",
        "  ✗ fail: an empty store prints nothing",
        &rule("↩ task 2 back to the Executor (try 2) with the Tester’s failure", 108),
        &header("Executor  gpt-6.2-sol · medium · task 2, try 2", 108),
        "  ▸ exec_command    cargo test --offline --quiet   ✓ 38 passed",
    ].join("\n"));
    assert_eq!(inside(&fx.render(50, 14), 50), [
        &header("Tester  task 2", 50),
        "  ▸ Bash  cargo test --offline --quiet  ✗ 1",
        "  ✗ fail: an empty store prints nothing",
        "─▸ frag  ↩ task 2 back to the Executor (try 2) wi…",
        &header("Executor  task 2, try 2", 50),
        "  ▸ exec_command  cargo test --offline --…  ✓ 38",
    ].join("\n"));
}

#[test]
fn codex_patch_displays_each_file_and_expands_as_diff() {
    let mut fx = Fixture::new();
    let executor = fx.turn(Role::Executor, "codex", "gpt-6.2-sol", "medium", 1);
    let files = json!([
        {"path":"/home/user/crew/src/cli.rs","diff":"--- a/src/cli.rs\n+++ b/src/cli.rs\n@@ -1 +1,2 @@\n-old\n+new\n+line"},
        {"path":"/home/user/.config/zsh/aliases.zsh","diff":"+alias fcl='frag crew ls'"},
    ]);
    let tool = fx.in_turn(executor, "tool_start", &files.to_string(), json!({"name":"fileChange"}));
    assert_eq!(inside(&fx.render(108, 6), 108), [
        &header("Executor  gpt-6.2-sol · medium · task 2", 108),
        "  ▸ apply_patch     src/cli.rs   +2 −1",
        "  ▸ apply_patch     ~/.config/zsh/aliases.zsh   +1",
    ].join("\n"));
    let detail = fx.0.rows[0].tool.as_ref().unwrap().expanded();
    fx.0.expanded = Some((tool, detail));
    assert!(inside(&fx.render(108, 15), 108).contains("    @@ -1 +1,2 @@\n    -old\n    +new\n    +line"));
}

#[test]
fn mcp_call_uses_short_name_and_known_result() {
    let mut fx = Fixture::new();
    let planner = fx.turn(Role::Planner, "claude", "claude-opus-5-5", "high", 1);
    let call = fx.in_turn(planner, "tool_start", r#"{"limit":5,"query":"crew cli"}"#,
        json!({"name":"mcp__frag__memory_query"}));
    fx.add("tool_result", Some(Role::Planner), Some(call), r#"[{"type":"text","text":"2 hits"}]"#, json!({"ok":true}));
    assert_eq!(inside(&fx.render(108, 6), 108), [
        &header("Planner  claude-opus-5-5 · high · task 2", 108),
        "  ▸ memory_query    crew cli   ✓ 2 hits",
    ].join("\n"));
    assert_eq!(fx.0.rows[0].tool.as_ref().unwrap().expanded(), "limit 5\nquery crew cli\n2 hits");
}

#[test]
fn subagent_nests_tools_and_aligns_usage() {
    let mut fx = Fixture::new();
    let planner = fx.turn(Role::Planner, "claude", "claude-opus-5-5", "high", 1);
    let sub = fx.in_turn(planner, "subagent_start", "find CLI subcommands", json!({"name":"Explore"}));
    fx.add("tool_start", Some(Role::Planner), Some(sub), r#"{"pattern":"Subcommand","path":"src/cli.rs"}"#, json!({"name":"Grep"}));
    fx.add("tool_result", Some(Role::Planner), Some(sub), "Finished", json!({"tokens":31_000}));
    let subhead = "  ▸ Explore  subagent find CLI subcommands";
    let tail = "✓ 1 tool · 31k tok";
    let subhead = format!("{subhead}{}{tail}", " ".repeat(108 - display_width(subhead) - display_width(tail) - 2));
    assert!(fx.render(108, 6).contains("▸ 2 steps · 1 tool, 1 search · running Grep…"));
    fx.open_group(sub);
    assert_eq!(inside(&fx.render(108, 6), 108), [
        &header("Planner  claude-opus-5-5 · high · task 2", 108),
        "  ▾ 2 steps · 1 tool, 1 search · running Grep…",
        &subhead,
        "    ▸ Grep            Subcommand",
    ].join("\n"));
}

#[test]
fn coordinator_answer_stays_with_question() {
    let mut fx = Fixture::new();
    fx.add("user", None, None, "Add crew ls", Value::Null);
    let executor = fx.turn(Role::Executor, "codex", "gpt-6.2-sol", "medium", 1);
    fx.in_turn(executor, "question", "Should crew ls show archived sessions?", json!({"question_id":3}));
    let coordinator = fx.turn(Role::Coordinator, "claude", "claude-haiku-5-5", "low", 1);
    fx.in_turn(coordinator, "answer", "No, --all adds them.", json!({"question_id":3,"answered_by":"coordinator"}));
    assert_eq!(inside(&fx.render(108, 8), 108), [
        "", "  ❯ Add crew ls", "", "",
        &header("Executor  gpt-6.2-sol · medium · task 2", 108),
        "  ? asks: Should crew ls show archived sessions?  crew_ask",
        "  ↳ Coordinator: No, --all adds them.  answered without you",
    ].join("\n"));
}

fn rule(text: &str, width: usize) -> String {
    let prefix = format!("── frag  {text} ");
    format!("{prefix}{}", "─".repeat(width - display_width(&prefix)))
}

#[test]
fn pause_and_resume_are_separate_rules_without_stops() {
    let mut fx = Fixture::new();
    let pause = fx.add("paused", None, None, "Paused by user", Value::Null);
    let resume = fx.add("resumed", None, None, "Resumed by user", Value::Null);
    for width in [108, 50] {
        assert_eq!(fx.render(width, 4), [rule("Paused by user", width.into()), rule("Resumed by user", width.into())].join("\n"));
        assert_eq!(fx.0.view.borrow().rows.iter().map(|row| (row.key, row.stop)).collect::<Vec<_>>(),
            [(ChatKey::Row(pause), false), (ChatKey::Row(resume), false)]);
    }
}

#[test]
fn approval_and_review_completion() {
    let mut fx = Fixture::new();
    let executor = fx.turn(Role::Executor, "codex", "gpt-6.2-sol", "medium", 1);
    fx.in_turn(executor, "permission", "apply_patch ~/.config/zsh/aliases.zsh, outside the folder", json!(5));
    fx.add("permission_answer", None, None, "Allowed", json!(5));
    let reviewer = fx.turn(Role::Reviewer, "agy", "gemini-4-hydrogen", "high", 1);
    fx.in_turn(reviewer, "accepted", "Accepted task 42", json!({
        "task_ord":2,"snapshot":true,"files":2,"stat":"2 files changed, 60 insertions(+), 3 deletions(-)","all_done":true
    }));
    fx.handoff(reviewer, "crew_review", json!({"verdict":"pass","findings":[]}));
    let rule = "── frag  task 2 accepted · snapshot t2-after · 2 files +60 −3 · all tasks done ";
    assert_eq!(inside(&fx.render(108, 12), 108), [
        &header("Executor  gpt-6.2-sol · medium · task 2", 108),
        "  ! approval: apply_patch ~/.config/zsh/aliases.zsh, outside the folder  approvals: ask",
        "  ✓ allowed by you · 14:12",
        &header("Reviewer  gemini-4-hydrogen · high · task 2", 108),
        "  ✓ accept",
        &format!("{rule}{}", "─".repeat(108 - display_width(rule))),
    ].join("\n"));
}

#[test]
fn multiline_approval_folds_until_expanded_and_messages_render_markdown() {
    let mut fx = Fixture::new();
    let planner = fx.turn(Role::Planner, "agy", "gemini-4-neon", "high", 1);
    let perm = fx.in_turn(planner, "permission",
        "echo \"=== TOOLS ===\"\nfor cmd in ddcutil hyprctl; do echo $cmd; done\nWaitMsBeforeAsync: 10000", json!(7));
    fx.add("permission_answer", None, None, "Allowed", json!(7));
    fx.in_turn(planner, "message", "# Summary\n\nChecked **both** monitors with `ddcutil`:\n- LG DualUp\n- Gigabyte M27Q", Value::Null);
    let collapsed = inside(&fx.render(108, 14), 108);
    assert!(collapsed.contains("▸ ! approval: echo \"=== TOOLS ===\""), "{collapsed}");
    assert!(!collapsed.contains("WaitMsBeforeAsync"), "{collapsed}");
    assert!(collapsed.contains("Summary") && !collapsed.contains("# Summary"), "{collapsed}");
    assert!(collapsed.contains("Checked both monitors with ddcutil:") && !collapsed.contains("**both**"), "{collapsed}");
    assert!(collapsed.contains("• LG DualUp"), "{collapsed}");

    fx.0.expanded = Some((perm, "echo \"=== TOOLS ===\"\nfor cmd in ddcutil hyprctl; do echo $cmd; done\nWaitMsBeforeAsync: 10000".into()));
    let expanded = inside(&fx.render(108, 16), 108);
    assert!(expanded.contains("▾ ! approval: echo \"=== TOOLS ===\"") && expanded.contains("WaitMsBeforeAsync: 10000"), "{expanded}");
}

#[test]
fn pytest_gives_a_summary_and_an_arbitrary_exit_gives_its_code() {
    let mut fx = Fixture::new();
    let executor = fx.turn(Role::Executor, "codex", "gpt-6.2-sol", "medium", 1);
    let run = fx.in_turn(executor, "tool_start", "pytest", json!({"name":"commandExecution"}));
    fx.open_group(run);
    fx.add("tool_result", Some(Role::Executor), Some(run),
        "===== 1 failed, 38 passed, 1 skipped in 0.22s =====", json!({"ok":false,"exit_code":1}));
    let run = fx.in_turn(executor, "tool_start", "make check", json!({"name":"commandExecution"}));
    fx.0.expanded = Some((run, "make check".into()));
    fx.add("tool_result", Some(Role::Executor), Some(run), "process ended", json!({"ok":false,"exit_code":1}));
    assert_eq!(inside(&fx.render(108, 7), 108), [
        &header("Executor  gpt-6.2-sol · medium · task 2", 108),
        "  ▾ 2 steps · 2 commands",
        "  ▸ exec_command    pytest   ✗ 1 failed",
        "  ▾ exec_command    make check   ✗ exit 1",
        "    make check",
        "    process ended",
    ].join("\n"));
}

#[test]
fn long_turn_survives_every_width() {
    let mut fx = Fixture::new();
    let executor = fx.turn(Role::Executor, "codex", "gpt-6.2-sol", "medium", 1);
    fx.open_group(executor + 1);
    for line in 0..55 {
        let command = format!("/usr/bin/bash -lc 'sed -n {line}p src/界👩‍💻.rs'");
        let tool = fx.in_turn(executor, "tool_start", &command, json!({"name":"commandExecution"}));
        fx.add("tool_result", Some(Role::Executor), Some(tool),
            r#"{"aggregatedOutput":"test result: ok. 6 passed; 0 failed","status":"completed","exitCode":0}"#, Value::Null);
    }
    fx.in_turn(executor, "tool_start", r#"[{"diff":"@@ -1 +1 @@\n-old\n+new…"#, json!({"name":"fileChange"}));
    fx.in_turn(executor, "file_change", "/home/user/crew/src/tui/crew_chat.rs", Value::Null);
    fx.in_turn(executor, "message", &format!("{}\nDone", "界 #️ 👩‍💻 ".repeat(150)), Value::Null);
    for width in 20..=160 {
        let view = fx.render(width, 10);
        assert!(view.contains("Done"), "{width}: {view}");
    }
}

#[test]
fn verdict_precedes_its_acceptance_even_with_intervening_rules() -> Result<()> {
    let mut fx = Fixture::new();
    let reviewer = fx.turn(Role::Reviewer, "agy", "gemini", "high", 1);
    let accepted = fx.in_turn(reviewer, "accepted", "", json!({"task_ord":2}));
    let dispatched = fx.add("task_dispatched", Some(Role::Executor), None, "",
        json!({"task_ord":3,"try":1,"reason":"Check a clean checkout before publishing the report"}));
    let approvals = fx.add("approvals", None, None, "", json!({"from":"auto","to":"ask"}));
    fx.handoff(reviewer, "crew_review", json!({"verdict":"pass","findings":[]}));
    let verdict = fx.0.cursor;
    let out = fx.render(50, 25);
    for text in ["✓ accept", "task 2 accepted", "task 3 to Executor", "Check a clean", "approvals auto → ask"] {
        assert!(out.contains(text), "{text}\n{out}");
    }
    assert_eq!(fx.0.view.borrow().rows.iter().map(|row| row.key).collect::<Vec<_>>(),
        [ChatKey::Header(reviewer), ChatKey::Row(verdict), ChatKey::Row(accepted),
         ChatKey::Row(dispatched), ChatKey::Row(approvals)]);
    fx.0.selected = Some(ChatKey::Row(dispatched));
    fx.0.key(&context(), "fixture", KeyCode::Enter)?;
    assert!(fx.render(50, 25).contains("publishing the report"));
    Ok(())
}

#[test]
fn cargo_counts_from_a_clipped_result_are_labeled_partial() {
    let mut fx = Fixture::new();
    let executor = fx.turn(Role::Executor, "codex", "gpt", "medium", 1);
    let run = fx.in_turn(executor, "tool_start", "cargo test", json!({"name":"commandExecution"}));
    fx.add("tool_result", Some(Role::Executor), Some(run), "test result: ok. 38 passed; 0 failed\n…",
        json!({"complete_output":true,"exit_code":0,"ok":true,"output_tail":"test result: ok. 2 passed; 0 failed"}));
    for width in [50, 108] {
        let out = fx.render(width, 10);
        assert!(out.contains("partial · ✓ 2 passed"), "{out}");
    }
}

#[test]
fn read_ranges_and_recorded_memory_attribution_are_visible() {
    let mut fx = Fixture::new();
    let executor = fx.turn(Role::Executor, "codex", "gpt", "medium", 1);
    fx.in_turn(executor, "tool_start", r#"{"file_path":"src/cli.rs","offset":200,"limit":60}"#, json!({"name":"Read"}));
    fx.in_turn(executor, "question", "Include archived crews?", json!(5));
    let coordinator = fx.turn(Role::Coordinator, "claude", "haiku", "low", 1);
    fx.in_turn(coordinator, "answer", "Only with --all.",
        json!({"question_id":5,"answered_by":"coordinator","source":"memory","reason":"Match the existing CLI."}));
    let out = fx.render(108, 12);
    for text in ["src/cli.rs:200–259", "answered without you, from memory", "Match the existing CLI."] {
        assert!(out.contains(text), "{text}\n{out}");
    }
}

#[test]
fn coordinator_tool_stops_with_batched_results() {
    for reversed in [false, true] {
        let mut fx = Fixture::new();
        let turn = fx.turn(Role::Coordinator, "claude", "haiku", "low", 1);
        let memory = fx.in_turn(turn, "tool_start", r#"{"query":"crew"}"#, json!({"name":"mcp__frag__memory_query"}));
        let history = fx.in_turn(turn, "tool_start", r#"{"turns":"1-3"}"#, json!({"name":"mcp__frag__history_show"}));
        let mut results = [(memory, "no matches"), (history, "t1 user: A\nt1 agent: B\n[t2#1 Read] src/lib.rs\nt3 user: C")];
        if reversed { results.reverse(); }
        for (id, result) in results {
            fx.add("tool_result", Some(Role::Coordinator), Some(id), result, json!({"ok":true}));
        }
        fx.in_turn(turn, "message", "The requested result.", Value::Null);
        assert!(fx.render(80, 8).contains("▸ 2 steps · 2 tools"));
        fx.open_group(memory);
        let screen = fx.render(80, 8);
        let memory_line = screen.lines().find(|line| line.contains("memory_query")).unwrap();
        let history_line = screen.lines().find(|line| line.contains("history_show")).unwrap();
        assert!(memory_line.contains("✓ 0 hits") && history_line.contains("✓ 3 turns"), "{screen}");
        fx.0.scroll(KeyCode::Up);
        assert_eq!(fx.0.selected, Some(ChatKey::Row(history)));
        fx.0.scroll(KeyCode::Up);
        assert_eq!(fx.0.selected, Some(ChatKey::Row(memory)));
        fx.0.scroll(KeyCode::Up);
        assert_eq!(fx.0.selected, Some(ChatKey::Group(memory)));
        fx.0.scroll(KeyCode::Up);
        assert_eq!(fx.0.selected, Some(ChatKey::Header(turn)));
        fx.0.scroll(KeyCode::Down);
        assert_eq!(fx.0.selected, Some(ChatKey::Group(memory)));
        fx.0.scroll(KeyCode::Down);
        assert_eq!(fx.0.selected, Some(ChatKey::Row(memory)));
    }
}

fn context() -> Ctx {
    Ctx { store: crate::store::Store::open_in_memory().unwrap(), paths: crate::config::Paths::with_home(Path::new("/fixture")),
        cfg: crate::config::Config::default() }
}

#[test]
fn scroll_visits_prose_line_by_line_and_pins_the_view() {
    let mut fx = Fixture::new();
    let turn = fx.turn(Role::Coordinator, "claude", "haiku", "low", 1);
    let read = fx.in_turn(turn, "tool_start", r#"{"file_path":"notes.txt"}"#, json!({"name":"Read"}));
    fx.in_turn(turn, "message", "one\ntwo\nthree\nfour\nfive\nsix", Value::Null);
    let next = fx.in_turn(turn, "tool_start", "check status", json!({"name":"Bash"}));
    fx.render(80, 3);
    fx.0.scroll(KeyCode::Home);
    fx.0.scroll(KeyCode::Down);
    assert_eq!(fx.0.selected, Some(ChatKey::Row(read)));
    for (top, seen) in [(1, "two"), (2, "three"), (3, "four"), (4, "five"), (5, "six")] {
        fx.0.scroll(KeyCode::Down);
        assert_eq!(fx.0.view.borrow().top, top);
        assert_eq!(fx.0.selected, Some(ChatKey::Row(read)));
        assert!(fx.render(80, 3).contains(seen));
    }
    fx.0.scroll(KeyCode::Down);
    assert_eq!(fx.0.selected, Some(ChatKey::Row(next)));
    let before = fx.render(80, 3);
    fx.add("tool_result", Some(Role::Coordinator), Some(read), "", json!({"ok":true}));
    fx.in_turn(turn, "message", "New rows arrive.", Value::Null);
    assert_eq!(fx.render(80, 3), before);
    assert_eq!(fx.0.selected, Some(ChatKey::Row(next)));

    fx.0.scroll(KeyCode::PageUp);
    assert_eq!(fx.0.view.borrow().top, 3);
    fx.0.scroll(KeyCode::PageDown);
    assert_eq!(fx.0.view.borrow().top, 6);
    fx.0.scroll(KeyCode::End);
    assert!(fx.render(80, 3).contains("New rows arrive."));
    fx.in_turn(turn, "message", "Follow the tail.", Value::Null);
    assert!(inside(&fx.render(80, 3), 80).ends_with("Follow the tail."));
    assert!(fx.0.selected.is_none());
}

#[test]
fn turn_folds_from_its_header_and_keeps_a_result() -> Result<()> {
    let mut fx = Fixture::new();
    let turn = fx.turn(Role::Tester, "claude", "sonnet", "medium", 1);
    let tool = fx.in_turn(turn, "tool_start", "cargo test", json!({"name":"Bash"}));
    fx.add("tool_result", Some(Role::Tester), Some(tool), "test result: ok. 8 passed; 0 failed", json!({"ok":true}));
    let ctx = context();
    fx.render(80, 8);
    fx.0.key(&ctx, "fixture", KeyCode::Home)?;
    fx.0.key(&ctx, "fixture", KeyCode::Enter)?;
    let folded = fx.render(80, 8);
    assert_eq!(folded.lines().count(), 1);
    assert!(folded.contains("▸ Tester  1 tool · ✓ 8 passed"), "{folded}");
    assert_eq!(fx.0.selected, Some(ChatKey::Header(turn)));
    fx.0.key(&ctx, "fixture", KeyCode::Enter)?;
    assert!(fx.render(80, 8).contains("cargo test"));

    fx.add("approvals", None, None, "Approvals updated", Value::Null);
    fx.in_turn(turn, "message", "The tests passed.", Value::Null);
    fx.render(80, 8);
    fx.0.key(&ctx, "fixture", KeyCode::Enter)?;
    let folded = fx.render(80, 8);
    assert_eq!(folded.matches("Tester").count(), 1);
    assert!(folded.contains("1 tool · The tests passed.") && folded.contains("Approvals updated"), "{folded}");
    Ok(())
}

#[test]
fn agy_progress_executor_report_role_changes_and_memory_pass() -> Result<()> {
    let mut fx = Fixture::new();
    let planner = |model: &str| json!({"role":"planner","config":{"agent":"agy","model":model}});
    fx.add("role_changed", None, None, "Update planner", planner("hidden model"));
    fx.add("user", None, None, "Check the sample", Value::Null);
    fx.add("role_changed", None, None, "Update planner", planner("intermediate model"));
    fx.add("role_changed", None, None, "Update planner", planner("final model"));
    let exec = fx.turn(Role::Executor, "agy", "gemini", "high", 1);
    let thought = fx.in_turn(exec, "thinking", "Gather ", Value::Null);
    fx.in_turn(exec, "thinking", "evidence", Value::Null);
    let progress = fx.in_turn(exec, "message", "No special wording\n\n", Value::Null);
    let tool = fx.in_turn(exec, "tool_start", "sample command", json!({"name":"run_shell_command"}));
    fx.add("tool_result", Some(Role::Executor), Some(tool), "", json!({"ok":true}));
    fx.in_turn(exec, "message", "Checked the sample", Value::Null);
    fx.handoff(exec, "crew_done", json!({"summary":"Checked the sample","verification":"All checks passed"}));
    let report = fx.0.cursor;
    fx.in_turn(exec, "message", "Checked the sample", Value::Null);

    let coordinator = fx.turn(Role::Coordinator, "claude", "haiku", "low", 1);
    fx.in_turn(coordinator, "message", "The sample passed.", Value::Null);
    let memory = fx.add("memory_pass", None, None, "Memory pass", Value::Null);
    let pass = fx.turn(Role::Coordinator, "claude", "haiku", "low", 1);
    fx.in_turn(pass, "tool_start", "Notes query", json!({"name":"memory_query"}));
    fx.in_turn(pass, "message", "Saved nothing\nNothing was reusable.", Value::Null);

    let collapsed = fx.render(108, 30);
    assert!(!collapsed.contains("hidden model") && !collapsed.contains("intermediate model"), "{collapsed}");
    assert!(collapsed.contains("final model") && collapsed.contains("▸ 3 steps · thinking, progress, 1 command")
        && collapsed.contains("memory: saved nothing"), "{collapsed}");
    assert!(collapsed.contains("Verification: All checks passed") && collapsed.contains("The sample passed."));
    assert_eq!(collapsed.matches("Checked the sample").count(), 1);
    assert_eq!(collapsed.matches("memory:").count(), 1);
    assert!(!collapsed.contains("Gather evidence") && !collapsed.contains("Notes query"));
    let ctx = context();
    fx.0.selected = Some(ChatKey::Group(thought));
    fx.0.key(&ctx, "fixture", KeyCode::Enter)?;
    let open = fx.render(108, 30);
    assert!(open.contains("▸ thinking · Gather evidence") && open.contains("▸ progress · No special wording")
        && open.contains("✓ done"), "{open}");
    let view = fx.0.view.borrow();
    for (id, expected) in [(thought, true), (progress, true), (report, false), (memory, true)] {
        assert_eq!(view.rows.iter().find(|row| row.key == ChatKey::Row(id)).unwrap().stop, expected);
    }
    drop(view);

    assert!(open.contains("Verification: All checks passed"), "{open}");
    assert_eq!(open.matches("Checked the sample").count(), 1);
    fx.0.key(&ctx, "fixture", KeyCode::Enter)?;
    fx.0.selected = Some(ChatKey::Row(memory));
    fx.0.key(&ctx, "fixture", KeyCode::Enter)?;
    assert!(fx.render(108, 30).contains("Nothing was reusable."));
    Ok(())
}

#[test]
fn scrolling_stops_at_both_ends_and_the_selected_row_is_highlighted_whole() {
    let mut fx = Fixture::new();
    let turn = fx.turn(Role::Coordinator, "claude", "sonnet", "medium", 1);
    let tools = (0..6).map(|i| fx.in_turn(turn, "tool_start", &format!("command {i}"), json!({"name":"Bash"}))).collect::<Vec<_>>();
    fx.open_group(tools[0]);
    // A Chat longer than the pane and one that fits into it.
    for height in [4, 20] {
        fx.render(80, height);
        fx.0.scroll(KeyCode::Home);
        for _ in 0..20 { fx.0.scroll(KeyCode::Down); fx.render(80, height); }
        let last = (fx.0.view.borrow().top, fx.0.selected);
        assert_eq!(last.1, Some(ChatKey::Row(tools[5])));
        for _ in 0..20 { fx.0.scroll(KeyCode::Down); fx.render(80, height); }
        assert_eq!((fx.0.view.borrow().top, fx.0.selected), last);
        for _ in 0..40 { fx.0.scroll(KeyCode::Up); fx.render(80, height); }
        assert_eq!((fx.0.view.borrow().top, fx.0.selected), (0, Some(ChatKey::Header(turn))));
    }
    // Following the end without a selection, Down does not jump to the first row.
    fx.0.scroll(KeyCode::End);
    fx.0.scroll(KeyCode::Down);
    assert_eq!(fx.0.selected, None);

    fx.0.scroll(KeyCode::Up);
    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    terminal.draw(|frame| fx.0.draw(frame, frame.area(), true)).unwrap();
    let buffer = terminal.backend().buffer();
    let marked = |y: u16| (0..80).filter(|x| buffer[(*x, y)].style().add_modifier.contains(ratatui::style::Modifier::BOLD)
        && buffer[(*x, y)].bg == theme::selected().bg.unwrap_or(ratatui::style::Color::Reset)).count();
    assert_eq!((0..20).filter(|y| marked(*y) == 80).count(), 1);
}

#[test]
fn activity_group_collapses_thinking_progress_tools_and_approvals_with_ctrl_o() -> Result<()> {
    let mut fx = Fixture::new();
    let ctx = context();
    let turn = fx.turn(Role::Coordinator, "codex", "gpt", "high", 1);
    let thought = fx.in_turn(turn, "thinking", "First thought\nNext thought\nFull reasoning", Value::Null);
    let progress = fx.in_turn(turn, "progress", "Checking\nMore progress\nLast detail", Value::Null);
    let command = fx.in_turn(turn, "tool_start", "make test", json!({"name":"commandExecution"}));
    let approval = fx.in_turn(turn, "permission", "Allow check\nOnly the sample", json!(5));
    fx.add("permission_answer", None, None, "Allowed", json!(5));
    fx.in_turn(turn, "message", "The **next** check", Value::Null);
    fx.in_turn(turn, "tool_start", "notes.md", json!({"name":"Read"}));
    fx.in_turn(turn, "tool_start", "notes", json!({"name":"Grep"}));
    let reviewer = fx.turn(Role::Reviewer, "claude", "sonnet", "medium", 1);
    fx.in_turn(reviewer, "progress", "One note\nSecond line\nReviewer detail", Value::Null);

    let closed = inside(&fx.render(108, 30), 108);
    assert_eq!(closed, [
        &header("Coordinator  gpt · high", 108),
        "  ▸ 4 steps · thinking, progress, 1 command, 1 approval · running exec_command…",
        "  The next check",
        "  ▸ 2 steps · 1 read, 1 search · running Grep…",
        &header("Reviewer  sonnet · medium · task 2", 108),
        "  ▸ progress · One note Second line",
    ].join("\n"));
    assert!(inside(&fx.render(50, 30), 50).contains("running exec_command…"));
    fx.0.scroll(KeyCode::Home);
    fx.0.scroll(KeyCode::Down);
    assert_eq!(fx.0.selected, Some(ChatKey::Group(thought)));
    let enter = |fx: &mut Fixture| fx.0.key(&ctx, "fixture", KeyCode::Enter);
    enter(&mut fx)?;
    let group = inside(&fx.render(108, 30), 108);
    for part in ["▾ 4 steps", "▸ thinking · First thought", "▸ progress · Checking", "▸ exec_command",
        "▸ ! approval: Allow check", "✓ allowed by you", "▸ 2 steps"] {
        assert!(group.contains(part), "{part}\n{group}");
    }
    assert!(!group.contains("Full reasoning") && !group.contains("Only the sample"));
    enter(&mut fx)?;
    assert_eq!(inside(&fx.render(108, 30), 108), closed);
    enter(&mut fx)?;
    fx.render(108, 30);
    for (id, text) in [(thought, "▾ thinking\n    First thought\n    Next thought\n    Full reasoning"),
        (progress, "▾ progress\n    Checking\n    More progress\n    Last detail"),
        (command, "    make test"), (approval, "    Only the sample")]
    {
        fx.0.scroll(KeyCode::Down);
        assert_eq!(fx.0.selected, Some(ChatKey::Row(id)));
        enter(&mut fx)?;
        let expanded = inside(&fx.render(108, 30), 108);
        assert!(expanded.contains(text), "{text}\n{expanded}");
    }

    fx.0.toggle_expand_all();
    fx.add("tool_result", Some(Role::Coordinator), Some(command), "Completed check", json!({"ok":true}));
    let all = inside(&fx.render(108, 40), 108);
    for part in ["▾ 4 steps", "▾ 2 steps", "▾ thinking", "Full reasoning", "Last detail", "▾ exec_command",
        "Completed check", "Only the sample", "▾ Read", "▾ Grep", "Reviewer detail"] {
        assert!(all.contains(part), "{part}\n{all}");
    }
    assert!(!all.contains("running exec_command") && !all.contains('▸'));
    fx.0.toggle_expand_all();
    assert!(fx.0.open_groups.is_empty() && fx.0.expanded.is_none());
    assert_eq!(inside(&fx.render(108, 30), 108), closed.replace(" · running exec_command…", ""));
    Ok(())
}

#[test]
fn executor_report_is_expanded_by_default_and_user_prompt_has_padding() {
    let mut fx = Fixture::new();
    let planner = fx.turn(Role::Planner, "claude", "opus", "high", 1);
    fx.in_turn(planner, "message", "Ready", Value::Null);
    let prompt = fx.add("user", None, None, "Check the sample\nInclude tests", Value::Null);
    let exec = fx.turn(Role::Executor, "codex", "gpt", "high", 1);
    fx.in_turn(exec, "message", "**Updated** the sample", Value::Null);
    fx.handoff(exec, "crew_done", json!({"summary":"**Updated** the sample","verification":"Ran `cargo test`\n- **Passed**"}));
    let report = fx.0.cursor;
    fx.in_turn(exec, "message", "**Updated** the sample", Value::Null);
    fx.in_turn(exec, "message", "See `notes.md`", Value::Null);
    let view = inside(&fx.render(80, 20), 80);
    assert_eq!(view, [
        &header("Planner  opus · high · task 2", 80), "  Ready",
        "", "", "  ❯ Check the sample", "    Include tests", "", "",
        &header("Executor  gpt · high · task 2", 80),
        "  Updated the sample", "  Verification: Ran cargo test", "  • Passed", "  See notes.md",
    ].join("\n"));
    for id in [prompt, report] {
        assert!(!fx.0.view.borrow().rows.iter().find(|r| r.key == ChatKey::Row(id)).unwrap().stop);
    }
    let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
    terminal.draw(|frame| fx.0.draw(frame, frame.area(), false)).unwrap();
    let buffer = terminal.backend().buffer();
    let bg = |style: Style| style.bg.unwrap_or(ratatui::style::Color::Reset);
    for y in 3..=8 {
        for x in 0..80 {
            let style = if (4..=7).contains(&y) { theme::chat_user() } else { theme::plain() };
            assert_eq!(buffer[(x, y)].bg, bg(style), "{x},{y}");
            if !(5..=6).contains(&y) { assert_eq!(buffer[(x, y)].symbol(), " "); }
        }
    }
    let marker = &buffer[(2, 5)];
    assert_eq!(marker.symbol(), "❯");
    assert_eq!(marker.fg, theme::you().fg.unwrap_or(ratatui::style::Color::Reset));
    assert!(marker.modifier.contains(theme::you().add_modifier));
    assert!(buffer[(3, 10)].modifier.contains(theme::bold().add_modifier));
    let mut compact = Fixture::new();
    compact.add("user", None, None, "Check tests", Value::Null);
    for height in 1..=4 {
        assert_eq!(compact.render(160, height), "  ❯ Check tests");
    }
    assert_eq!(compact.render(10, 4), "  ❯ Check\n    tests");
}

#[test]
fn verdict_evidence_and_findings_render_markdown_without_a_stop() {
    let mut fx = Fixture::new();
    let tester = fx.turn(Role::Tester, "claude", "sonnet", "low", 1);
    fx.handoff(tester, "crew_test", json!({"result":"pass","evidence":"## Results\n- **Two** passed"}));
    let review = fx.turn(Role::Reviewer, "codex", "gpt", "medium", 1);
    fx.handoff(review, "crew_review", json!({"verdict":"fail","findings":["- Fix `main`","- Add **tests**"]}));
    let retry = fx.turn(Role::Tester, "agy", "gemini", "high", 2);
    fx.in_turn(retry, "check_failed", "Missing **file**\n- `data.txt`", json!(2));
    let view = inside(&fx.render(80, 20), 80);
    for part in ["✓ pass:\n    Results\n    • Two passed", "✗ revise:\n    • Fix main\n    • Add tests",
        "✗ fail:\n    Missing file\n    • data.txt"] {
        assert!(view.contains(part), "{part}\n{view}");
    }
    assert!(fx.0.view.borrow().rows.iter().all(|row| row.stop == matches!(row.key, ChatKey::Header(_))));
}

#[test]
fn approval_outcomes_fold_long_lines_and_stay_with_their_role() -> Result<()> {
    let mut fx = Fixture::new();
    let turn = fx.turn(Role::Planner, "agy", "gemini", "high", 1);
    let denied = fx.in_turn(turn, "permission_denied", "A long description of a request denied by the Planner", Value::Null);
    fx.in_turn(turn, "permission_bypassed", "A long description of a request allowed by the policy", Value::Null);
    fx.in_turn(turn, "permission_remembered", "Already allowed\nRemembered path", Value::Null);
    let next = fx.turn(Role::Planner, "agy", "gemini", "high", 1);
    fx.in_turn(next, "thinking", "New turn", Value::Null);
    let folded = inside(&fx.render(50, 20), 50);
    assert!(folded.contains("▸ 3 steps · 3 approvals") && folded.contains("▸ thinking · New turn"), "{folded}");
    fx.open_group(denied);
    let group = inside(&fx.render(50, 20), 50);
    assert_eq!(group.lines().count(), 7);
    for marker in ["▸ ✗ denied:", "▸ ✓ A long", "▸ ✓ Already allowed"] { assert!(group.contains(marker), "{group}"); }
    fx.0.toggle_expand_all();
    let all = inside(&fx.render(50, 20), 50);
    for text in ["the Planner", "the policy", "Remembered path", "▾ thinking"] { assert!(all.contains(text), "{all}"); }
    fx.0.selected = Some(ChatKey::Group(denied));
    fx.0.key(&context(), "fixture", KeyCode::Enter)?;
    let closed = inside(&fx.render(50, 20), 50);
    assert!(closed.contains("▸ 3 steps") && !closed.contains("Remembered path") && closed.contains("▾ thinking"), "{closed}");
    Ok(())
}

#[test]
fn chat_keeps_only_final_reply_when_pre_handoff_commentary_precedes_it() {
    let mut fx = Fixture::new();
    let turn = fx.turn(Role::Coordinator, "codex", "gpt", "low", 1);
    fx.in_turn(turn, "message", "All 15 tests passed. Moving on.", Value::Null);
    let call = fx.in_turn(turn, "tool_start", r#"{"role":"executor"}"#, json!({"name":"mcp__frag__crew_run"}));
    fx.add("tool_result", Some(Role::Coordinator), Some(call), "Action queued.", json!({"ok":true}));
    fx.in_turn(turn, "message", "Ovladac presiel testami. Nasleduje widget.", Value::Null);
    fx.add("task_dispatched", Some(Role::Coordinator), Some(turn), "Task 3 to Executor", json!({"try":1}));
    fx.handoff(turn, "crew_run", json!({"role":"executor","task":3}));
    let rendered = fx.render(108, 20);
    assert!(rendered.contains("Ovladac presiel testami. Nasleduje widget."), "{rendered}");
    assert!(!rendered.contains("All 15 tests passed."), "{rendered}");
}

#[test]
fn unchanged_long_chat_reuses_layout_and_refreshes_for_new_events() {
    let mut fx = Fixture::new();
    for i in 0..2000 {
        fx.add("user", None, None, &format!("A long message {i} {}", "more text ".repeat(20)), Value::Null);
    }
    let start = std::time::Instant::now();
    let first = fx.render(120, 30);
    let elapsed = start.elapsed();
    let layout = fx.0.view.borrow().rows.as_ptr();
    let redraw = std::time::Instant::now();
    for _ in 0..5 { assert_eq!(fx.render(120, 30), first); }
    eprintln!("2000 messages, first {elapsed:?}, mean redraw {:?}", redraw.elapsed() / 5);
    assert_eq!(fx.0.view.borrow().rows.as_ptr(), layout);
    measure_drag(&fx.0);
    assert_eq!(fx.0.view.borrow().rows.as_ptr(), layout);
    fx.add("user", None, None, "Latest", Value::Null);
    assert!(fx.render(120, 30).contains("Latest"));
    assert!(fx.render(50, 16).contains("Latest"));
}

#[test]
fn empty_refresh_preserves_chat_layout() -> Result<()> {
    let mut fx = Fixture::new();
    let dir = tempfile::tempdir()?;
    let tracker = crate::crew::changes::Tracker::new(crate::crew::model::Changes::Off,
        dir.path(), dir.path(), "sample", &[], (10, 1))?;
    let ctx = context();
    fx.add("user", None, None, "Hello", Value::Null);
    fx.0.refresh(&ctx, "sample", &tracker)?;
    fx.render(80, 20);
    fx.0.refresh(&ctx, "sample", &tracker)?;
    assert_eq!(fx.0.view.borrow().width, 80);
    Ok(())
}

fn measure_drag(chat: &Chat) {
    use crossterm::event::{KeyModifiers, MouseEvent, MouseButton::Left, MouseEventKind::*};
    let mut selection = selection::Selection::default();
    let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
    let mut draw = |mark: &mut selection::Selection| {
        terminal.draw(|f| {
            selection::begin(true, None);
            chat.draw(f, f.area(), false);
            mark.finish();
            mark.paint(f);
        }).unwrap();
    };
    draw(&mut selection);
    let at = |kind, x| MouseEvent { kind, column: x, row: 26, modifiers: KeyModifiers::NONE };
    selection.handle(at(Down(Left), 4));
    let now = std::time::Instant::now();
    for x in 5..105 {
        assert!(selection.handle(at(Drag(Left), x)).changed);
        assert!(!selection.handle(at(Drag(Left), x)).changed);
        draw(&mut selection);
    }
    let elapsed = now.elapsed();
    assert!(selection.handle(at(Up(Left), 104)).copy.is_some());
    eprintln!("2000 messages, 120x30 drag, 100 changed and 100 repeated positions, mean frame {:?}", elapsed / 100);
}
