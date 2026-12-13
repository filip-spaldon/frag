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

fn header(label: &str, width: usize) -> String {
    format!("{label}{}14:12", " ".repeat(width - display_width(label) - 5))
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

    let wide = fx.render(108, 12);
    assert_eq!(wide, [
        &header("Tester  claude-sonnet-5-5 · medium · task 2", 108),
        "  ▸ Bash            cargo test --offline --quiet   ✗ 1 failed",
        "  ✗ fail: an empty store prints nothing", "",
        &rule("↩ task 2 back to the Executor (try 2) with the Tester’s failure", 108), "",
        &header("Executor  gpt-6.2-sol · medium · task 2, try 2", 108),
        "  ▸ exec_command    cargo test --offline --quiet   ✓ 38 passed",
    ].join("\n"));
    assert_eq!(fx.render(50, 12), [
        &header("Tester  task 2", 50),
        "  ▸ Bash  cargo test --offline --quiet  ✗ 1",
        "  ✗ fail: an empty store prints nothing", "",
        &rule("↩ task 2 back to the Executor (try 2) ", 50),
        "         with the Tester’s failure", "",
        &header("Executor  task 2, try 2", 50),
        "  ▸ exec_command  cargo test --offline --qu…  ✓ 38",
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
    assert_eq!(fx.render(108, 6), [
        &header("Executor  gpt-6.2-sol · medium · task 2", 108),
        "  ▸ apply_patch     src/cli.rs   +2 −1",
        "  ▸ apply_patch     ~/.config/zsh/aliases.zsh   +1",
    ].join("\n"));
    let detail = fx.0.rows[0].tool.as_ref().unwrap().expanded();
    fx.0.expanded = Some((tool, detail));
    assert!(fx.render(108, 15).contains("    @@ -1 +1,2 @@\n    -old\n    +new\n    +line"));
}

#[test]
fn mcp_call_uses_short_name_and_known_result() {
    let mut fx = Fixture::new();
    let planner = fx.turn(Role::Planner, "claude", "claude-opus-5-5", "high", 1);
    let call = fx.in_turn(planner, "tool_start", r#"{"limit":5,"query":"crew cli"}"#,
        json!({"name":"mcp__frag__memory_query"}));
    fx.add("tool_result", Some(Role::Planner), Some(call), r#"[{"type":"text","text":"2 hits"}]"#, json!({"ok":true}));
    assert_eq!(fx.render(108, 6), [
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
    let tail = "1 tool · 31k tok";
    let subhead = format!("{subhead}{}{tail}", " ".repeat(108 - display_width(subhead) - display_width(tail)));
    assert_eq!(fx.render(108, 6), [
        &header("Planner  claude-opus-5-5 · high · task 2", 108),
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
    assert_eq!(fx.render(108, 8), [
        &header("You  #1", 108),
        "  Add crew ls", "",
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
fn pause_and_resume_are_separate_selectable_rules() {
    let mut fx = Fixture::new();
    let pause = fx.add("paused", None, None, "Paused by user", Value::Null);
    let resume = fx.add("resumed", None, None, "Resumed by user", Value::Null);
    for width in [108, 50] {
        assert_eq!(fx.render(width, 4), [rule("Paused by user", width.into()), rule("Resumed by user", width.into())].join("\n"));
        assert_eq!(fx.0.view.borrow().rows.iter().map(|row| row.0).collect::<Vec<_>>(), [pause, resume]);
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
    assert_eq!(fx.render(108, 12), [
        &header("Executor  gpt-6.2-sol · medium · task 2", 108),
        "  ! approval: apply_patch ~/.config/zsh/aliases.zsh, outside the folder  approvals: ask",
        "  ✓ allowed by you · 14:12", "",
        &header("Reviewer  gemini-4-hydrogen · high · task 2", 108),
        "  ✓ accept", "",
        &format!("{rule}{}", "─".repeat(108 - display_width(rule))),
    ].join("\n"));
}

#[test]
fn pytest_gives_a_summary_and_an_arbitrary_exit_gives_its_code() {
    let mut fx = Fixture::new();
    let executor = fx.turn(Role::Executor, "codex", "gpt-6.2-sol", "medium", 1);
    let run = fx.in_turn(executor, "tool_start", "pytest", json!({"name":"commandExecution"}));
    fx.add("tool_result", Some(Role::Executor), Some(run),
        "===== 1 failed, 38 passed, 1 skipped in 0.22s =====", json!({"ok":false,"exit_code":1}));
    let run = fx.in_turn(executor, "tool_start", "make check", json!({"name":"commandExecution"}));
    fx.0.expanded = Some((run, "make check".into()));
    fx.add("tool_result", Some(Role::Executor), Some(run), "process ended", json!({"ok":false,"exit_code":1}));
    assert_eq!(fx.render(108, 6), [
        &header("Executor  gpt-6.2-sol · medium · task 2", 108),
        "  ▸ exec_command    pytest   ✗ 1 failed",
        "  ▸ exec_command    make check   ✗ exit 1",
        "    make check",
        "    process ended",
    ].join("\n"));
}

#[test]
fn long_turn_survives_every_width() {
    let mut fx = Fixture::new();
    let executor = fx.turn(Role::Executor, "codex", "gpt-6.2-sol", "medium", 1);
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
        assert!(view.ends_with("Done"), "{width}: {view}");
    }
}

#[test]
fn verdict_precedes_its_acceptance_even_with_intervening_rules() {
    let mut fx = Fixture::new();
    let reviewer = fx.turn(Role::Reviewer, "agy", "gemini", "high", 1);
    let accepted = fx.in_turn(reviewer, "accepted", "", json!({"task_ord":2}));
    let dispatched = fx.add("task_dispatched", Some(Role::Executor), None, "",
        json!({"task_ord":3,"try":1,"reason":"Check a clean checkout before publishing the report"}));
    let approvals = fx.add("approvals", None, None, "", json!({"from":"auto","to":"ask"}));
    fx.handoff(reviewer, "crew_review", json!({"verdict":"pass","findings":[]}));
    let verdict = fx.0.cursor;
    let out = fx.render(50, 25);
    for text in ["✓ accept", "task 2 accepted", "task 3 to Executor", "publishing the report", "approvals auto → ask"] {
        assert!(out.contains(text), "{text}\n{out}");
    }
    assert_eq!(fx.0.view.borrow().rows.iter().map(|row| row.0).collect::<Vec<_>>(),
        [verdict, accepted, dispatched, approvals]);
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
