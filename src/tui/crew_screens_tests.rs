//! Rebuild the design frames from an isolated store, then capture the normal App draw path.
//! env -u NO_COLOR cargo test --offline capture_crew_design_screens -- --ignored
use super::*;
use anyhow::Context;
use crate::crew::{
    changes::{Tracker, clear_git_env},
    config::{CrewConfig, RoleConfig},
    db::{self, EventInput},
    driver::mock::Script,
    engine::{Engine, NewCrew},
    model::{Approvals, Changes, Role, Task, TaskInput, TaskStatus},
};
use chrono::{Local, TimeZone};
use rusqlite::params;
use serde_json::{Value, json};
use std::{fmt::Write as _, fs, path::Path};

const TITLE: &str = "frag crew ls a alias fcl";
const NARROW_TITLE: &str = "TUI search covers side questions";
const GOAL: &str = "`frag crew ls` lists crew sessions with their state; the zsh alias fcl runs it.";
const PROMPT: &str = "pridaj `frag crew ls` (zoznam crew sessions so stavom) a do zsh alias fcl";
const ALIAS_QUESTION: &str = "Where should alias fcl go? ~/.config/zsh has aliases.zsh and .zshrc.";
const OPTIONS: [&str; 2] = ["aliases.zsh  (your other aliases are there)", ".zshrc"];
const SIZES: [(u16, u16); 5] = [(160, 40), (120, 30), (60, 16), (50, 30), (160, 8)];
const SCREENS: [&str; 39] = [
    "approvals", "approve", "chat", "clarify", "console", "continue", "diff", "done", "git", "list",
    "model", "narrow", "new", "new-agent", "panes", "plan", "preset", "question", "rate", "roles", "route",
    "levels", "routing", "folder", "track", "title", "message",
    "message-commands", "message-changes", "message-questions", "message-routing", "message-preset",
    "message-role", "message-agent", "message-undo", "message-fix", "message-subagents", "message-mentions", "message-image",
];

fn role_config(role: Role) -> RoleConfig {
    let (agent, model, effort) = match role {
        Role::Coordinator => (AgentKind::Claude, "haiku", "low"),
        Role::Planner => (AgentKind::Claude, "opus", "high"),
        Role::Executor => (AgentKind::Codex, "gpt-6.2-sol", "medium"),
        Role::Tester => (AgentKind::Claude, "sonnet", "medium"),
        Role::Reviewer => (AgentKind::Agy, "gemini-4-hydrogen", "high"),
    };
    RoleConfig { agent, model: model.into(), effort: effort.into(), subagents: Vec::new() }
}

fn reviewer_config() -> RoleConfig {
    role_config(Role::Tester)
}

fn design_tasks(narrow: bool) -> Vec<TaskInput> {
    let rows = if narrow {
        vec![
            ("Find side questions in search", "Include /btw and /side.", "cargo test tui::search"),
            ("Open the parent prompt", "Enter jumps to the parent turn.", "cargo test tui::search"),
            ("Highlight the side question", "Show the match in the parent prompt.", "cargo test tui::search"),
            ("Check both agents", "Cover Claude and Codex.", "cargo test tui::search"),
            ("Run the checks", "Run tests and Clippy.", "cargo clippy --offline"),
        ]
    } else {
        vec![
            ("frag crew ls in cli.rs",
                "Add `crew ls` to the clap tree: id, title, state, tasks done/all, last active.",
                "cargo build --offline; frag crew ls in a temp XDG_DATA_HOME"),
            ("Tests for crew ls", "A unit test for the row format and a CLI test with a filled store.",
                "cargo test --offline --quiet crew::ls"),
            ("Alias fcl in ~/.config/zsh",
                "One line in aliases.zsh: alias fcl='frag crew ls'. Outside the repo; snapshots track it.",
                "zsh -ic \"type fcl\""),
        ]
    };
    rows.into_iter().map(|(title, details, verify)| TaskInput {
        title: title.into(), details_md: details.into(), verify_md: verify.into(),
    }).collect()
}

fn git(folder: &Path, args: &[&str]) -> anyhow::Result<()> {
    let mut command = std::process::Command::new("git");
    clear_git_env(&mut command);
    let output = command.current_dir(folder).env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=Screen fixture", "-c", "user.email=fixture@example.invalid",
            "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
        .args(args).output()?;
    anyhow::ensure!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    Ok(())
}

fn seed_repo(folder: &Path, alias: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(folder.join("src/crew"))?;
    fs::create_dir_all(alias.parent().unwrap())?;
    let mut aliases = (1..=13).map(|i| format!("# Shell alias group {i}\n")).collect::<String>();
    aliases.push_str("alias lg='lazygit'\nalias fl='frag ls'\nalias fs='frag search'\n");
    fs::write(alias, aliases)?;
    fs::write(folder.join("src/cli.rs"), "use crate::store::Store;\n\nfn main() {}\n")?;
    fs::write(folder.join("src/crew/tests.rs"), "// Crew tests\n// End\n")?;
    git(folder, &["init", "-q", "-b", "feat/crew"])?;
    git(folder, &["config", "user.name", "Screen fixture"])?;
    git(folder, &["config", "user.email", "fixture@example.invalid"])?;
    git(folder, &["add", "."])?;
    git(folder, &["commit", "-qm", "Base"])
}

fn track_task(tracker: &mut Tracker, task: &Task, folder: &Path, alias: &Path, accepted: bool) -> anyhow::Result<()> {
    tracker.begin_task(task.id, &task.input.title)?;
    if !accepted { return Ok(()); }
    match task.ord {
        1 => {
            let mut cli = String::from("fn main() { crew_ls(); }\nfn crew_ls() {\n    println!(\"no crew sessions\");\n}\n");
            let mut crew = String::from("mod tests;\n");
            for i in 1..=38 { writeln!(cli, "// Crew list CLI fixture line {i}")?; }
            for i in 1..=17 { writeln!(crew, "// Crew listing fixture line {i}")?; }
            fs::write(folder.join("src/cli.rs"), cli)?;
            fs::write(folder.join("src/crew/mod.rs"), crew)?;
        }
        2 => {
            let path = folder.join("src/cli.rs");
            fs::write(&path, fs::read_to_string(&path)? + "\n// Include archived crews when --all is present.\nfn list_all() { crew_ls(); }\n")?;
            let mut tests = String::from(r#"#[test]
fn crew_ls_prints_one_line_per_session() {
    let store = Store::memory();
    seed_crew(&store, "frag crew ls a alias fcl");
    assert_eq!(ls_lines(&store).len(), 1);
}

#[test]
fn crew_ls_says_so_when_empty() {
    let empty = Store::memory();
    assert_eq!(ls_lines(&empty), ["no crew sessions"]);
}
"#);
            for i in 1..=37 { writeln!(tests, "// Additional crew listing case {i}")?; }
            fs::write(folder.join("src/crew/tests.rs"), tests)?;
        }
        3 => {
            if tracker.mode == Changes::Git {
                tracker.observe_edit(task.id, alias)?;
                fs::write(folder.join(".env"), "fixture protected file
")?;
            }
            else { tracker.before_edit(task.id, alias)?; }
            fs::write(alias, fs::read_to_string(alias)? + "alias fcl='frag crew ls'\n")?;
        }
        _ => unreachable!("three tasks in the diff fixtures"),
    }
    tracker.end_task(task.id, true)?;
    Ok(())
}

#[derive(Clone, Copy)]
struct Turn {
    role: Role,
    task: Option<i64>,
    id: i64,
    minute: u32,
}

struct Events<'a> {
    conn: &'a rusqlite::Connection,
    sid: &'a str,
    tasks: &'a [Task],
}

fn clock(minute: u32) -> i64 {
    Local.from_local_datetime(&Local::now().date_naive().and_hms_opt(14, minute, 0).unwrap())
        .single().unwrap().timestamp_millis()
}

impl Events<'_> {
    fn add(&self, minute: u32, event: EventInput<'_>) -> anyhow::Result<i64> {
        let id = db::event(self.conn, self.sid, event)?;
        self.conn.execute("UPDATE crew_events SET ts=?2 WHERE id=?1", (id, clock(minute)))?;
        Ok(id)
    }

    fn system(&self, minute: u32, kind: &str, text: &str, payload: Value) -> anyhow::Result<i64> {
        self.add(minute, EventInput { kind, role: None, task: None, parent: None, text, payload })
    }

    fn turn(&self, minute: u32, role: Role, ord: usize, attempt: u32, text: &str) -> anyhow::Result<Turn> {
        let spec = if role == Role::Reviewer && minute >= 16 { reviewer_config() } else { role_config(role) };
        let task = ord.checked_sub(1).map(|i| self.tasks[i].id);
        let id = self.add(minute, EventInput { kind: "turn", role: Some(role), task, parent: None, text,
            payload: json!({"agent":spec.agent, "model":spec.model, "effort":spec.effort, "try":attempt}) })?;
        Ok(Turn { role, task, id, minute })
    }

    fn child(&self, turn: Turn, kind: &str, text: &str, payload: Value) -> anyhow::Result<i64> {
        self.add(turn.minute, EventInput { kind, role: Some(turn.role), task: turn.task,
            parent: Some(turn.id), text, payload })
    }

    fn message(&self, turn: Turn, text: &str) -> anyhow::Result<()> {
        self.child(turn, "message", text, Value::Null)?;
        Ok(())
    }

    fn tool(&self, turn: Turn, name: &str, input: &str, result: &str, ok: bool) -> anyhow::Result<()> {
        let tool = self.child(turn, "tool_start", input, json!({"name":name}))?;
        self.child(Turn { id: tool, ..turn }, "tool_result", result, json!({"ok":ok}))?;
        Ok(())
    }

    fn chat_sample(&self) -> anyhow::Result<()> {
        self.system(0, "user", "Check the display for 界 and 👩‍💻.", Value::Null)?;
        let coordinator = self.turn(1, Role::Coordinator, 0, 1, "Look up the display requirements")?;
        let memory = self.child(coordinator, "tool_start", r#"{"query":"display width"}"#,
            json!({"name":"mcp__frag__memory_query"}))?;
        let history = self.child(coordinator, "tool_start", r#"{"turns":"1-3"}"#,
            json!({"name":"mcp__frag__history_show"}))?;
        self.child(Turn { id: history, ..coordinator }, "tool_result", "t1 user: Width\nt2 agent: Rows\nt3 user: Colors",
            json!({"ok":true}))?;
        self.child(Turn { id: memory, ..coordinator }, "tool_result", "2 hits", json!({"ok":true}))?;
        self.message(coordinator, "Check wrapping and colors at every terminal size.")?;
        let planner = self.turn(2, Role::Planner, 0, 1, "Plan the screen check")?;
        self.message(planner, "Check the reports, then compare both layouts.")?;
        self.system(2, "plan", "", json!({"first":1,"last":3}))?;
        let executor = self.turn(3, Role::Executor, 1, 1, "Check the terminal sample")?;
        self.tool(executor, "Read", r#"{"file_path":"docs/終端.md"}"#, "Display width fixture", true)?;
        self.tool(executor, "Bash", r#"{"command":"make screens"}"#, "Rendered sample: 界 and 👩‍💻", true)?;
        self.child(executor, "tool_start", r#"{"command":"make contrast"}"#, json!({"name":"Bash"}))?;
        self.child(executor, "question", "Should the answer include narrow terminals?", json!({"question_id":301}))?;
        self.system(4, "answer", "Yes, include 50 columns.", json!({"question_id":301}))?;
        let tester = self.turn(5, Role::Tester, 1, 1, "Check wide characters")?;
        self.handoff(tester, "crew_test", json!({"result":"pass","evidence":"Wide characters wrap cleanly."}))?;
        let reviewer = self.turn(6, Role::Reviewer, 1, 1, "Review the screen")?;
        self.child(reviewer, "thinking", "Checking the rule and role colors.", Value::Null)?;
        self.handoff(reviewer, "crew_review", json!({"verdict":"accept","evidence":"The two layouts preserve the same content."}))?;
        self.system(6, "accepted", "", json!({"task_ord":1,"all_done":true}))?;
        let coordinator = self.turn(7, Role::Coordinator, 0, 1, "Report the screen check")?;
        self.message(coordinator, "Both layouts keep 界 and 👩‍💻 readable.")?;
        Ok(())
    }

    fn patch(&self, turn: Turn, path: &str, plus: usize, minus: usize) -> anyhow::Result<()> {
        let patch = format!("@@ -1,{minus} +1,{plus} @@\n{}{}", "-old line\n".repeat(minus), "+new line\n".repeat(plus));
        let input = json!([{"path":path,"diff":patch}]).to_string();
        self.child(turn, "tool_start", &input, json!({"name":"fileChange"}))?;
        Ok(())
    }

    fn request(&self, turn: Turn, kind: &str, args: Value, status: &str) -> anyhow::Result<i64> {
        let id = db::enqueue(self.conn, self.sid, turn.role, &turn.id.to_string(), kind, &args)?;
        db::resolve(self.conn, self.sid, id, status, &Value::Null, "engine")?;
        Ok(id)
    }

    fn handoff(&self, turn: Turn, kind: &str, args: Value) -> anyhow::Result<()> {
        let id = self.request(turn, kind, args, "answered")?;
        self.child(turn, "handoff", kind, json!(id))?;
        Ok(())
    }

    fn route(&self, planned: bool) -> anyhow::Result<()> {
        self.system(2, "user", PROMPT, Value::Null)?;
        let coordinator = self.turn(2, Role::Coordinator, 0, 1, "Route the request")?;
        self.message(coordinator, "Vacsia zmena: CLI, testy a zsh config mimo repa. Najprv plan, potom Executor.")?;
        self.handoff(coordinator, "crew_run", json!({"role":"planner"}))?;
        let planner = self.turn(3, Role::Planner, 0, 1, GOAL)?;
        self.tool(planner, "memory_query", r#"{"query":"crew cli"}"#, "2 hits", true)?;
        let sub = self.child(planner, "subagent_start", "find CLI subcommands and their tests", json!({"name":"Explore"}))?;
        let nested = Turn { id: sub, ..planner };
        for (name, input) in [
            ("Bash", r#"{"command":"rg -n \"Subcommand\" src/cli.rs"}"#),
            ("Read", r#"{"file_path":"src/cli.rs","offset":200,"limit":60}"#),
            ("Read", r#"{"file_path":"src/crew/mod.rs"}"#),
            ("Read", r#"{"file_path":"src/crew/tests.rs"}"#),
            ("Grep", r#"{"pattern":"Subcommand","path":"src"}"#),
            ("Glob", r#"{"pattern":"tests/*.rs"}"#),
            ("Read", r#"{"file_path":"Cargo.toml"}"#),
            ("Read", r#"{"file_path":"SPEC.md"}"#),
            ("Read", r#"{"file_path":"src/main.rs"}"#),
        ] { self.child(nested, "tool_start", input, json!({"name":name}))?; }
        self.child(nested, "tool_result", "Found CLI subcommands and tests", json!({"tokens":31000}))?;
        self.tool(planner, "history_search", r#"{"query":"frag ls flags"}"#, "3 hits", true)?;
        if planned {
            self.add(4, EventInput { kind: "plan", role: Some(Role::Planner), task: None,
                parent: Some(planner.id), text: "Plan submitted", payload: json!({"first":1,"last":3,"test":true,"review":true}) })?;
            let first = &self.tasks[0];
            self.add(4, EventInput { kind: "task_dispatched", role: Some(Role::Executor), task: Some(first.id),
                parent: None, text: "Dispatched task 1", payload: json!({"task_ord":1,"try":1,"snapshot":true}) })?;
        }
        Ok(())
    }

    fn clarify(&self) -> anyhow::Result<()> {
        self.system(5, "approvals", "", json!({"from":"auto","to":"ask"}))?;
        let executor = self.turn(6, Role::Executor, 1, 1, "Add crew ls to the clap tree")?;
        self.tool(executor, "commandExecution", r#"rg -n "Ls {" src/cli.rs"#, "2 hits", true)?;
        let question = "should crew ls list archived sessions too?";
        let id = self.request(executor, "crew_ask", json!({"question":question}), "answered")?;
        self.child(executor, "question", question, json!(id))?;
        let coordinator = self.turn(6, Role::Coordinator, 0, 1, "Answer the Executor from memory")?;
        self.child(coordinator, "answer", "no; --all adds them, like frag ls.",
            json!({"question_id":id,"answered_by":"coordinator"}))?;
        Ok(())
    }

    fn retry(&self) -> anyhow::Result<()> {
        let tester = self.turn(8, Role::Tester, 1, 1, "Verify crew ls")?;
        self.tool(tester, "Bash", r#"{"command":"frag crew ls · frag crew ls --all"}"#, "2 rows · 3 rows", true)?;
        self.handoff(tester, "crew_test", json!({"result":"pass","evidence":"it builds; 2 crew sessions listed, --all adds the archived one"}))?;
        let reviewer = self.turn(8, Role::Reviewer, 1, 1, "Read the task diff")?;
        self.accept(reviewer, 1, false)?;
        self.handoff(reviewer, "crew_review", json!({"verdict":"pass","evidence":"matches the task; columns stay aligned for long titles"}))?;
        let executor = self.turn(9, Role::Executor, 2, 1, "Test crew ls")?;
        self.patch(executor, "src/crew/tests.rs", 36, 0)?;
        self.tool(executor, "commandExecution", "cargo test --offline --quiet crew::ls", "1 failed", false)?;
        self.patch(executor, "src/crew/tests.rs", 4, 2)?;
        self.tool(executor, "commandExecution", "cargo test --offline --quiet crew::ls", "6 passed", true)?;
        let tester = self.turn(10, Role::Tester, 2, 1, "Try an empty store")?;
        self.tool(tester, "Bash", r#"{"command":"XDG_DATA_HOME=$(mktemp -d) frag crew ls"}"#, "prints nothing", false)?;
        self.handoff(tester, "crew_test", json!({"result":"fail","evidence":"an empty store prints nothing; expected “no crew sessions”, and no test covers it"}))?;
        let coordinator = self.turn(11, Role::Coordinator, 0, 1, "Retry task 2")?;
        self.child(Turn { task: Some(self.tasks[1].id), ..coordinator }, "task_dispatched", "", json!({"task_ord":2,"try":2}))?;
        let executor = self.turn(12, Role::Executor, 2, 2, "Fix the empty-store message and its test")?;
        self.patch(executor, "src/cli.rs", 3, 0)?;
        self.patch(executor, "src/crew/tests.rs", 9, 0)?;
        self.tool(executor, "commandExecution", "cargo test --offline --quiet", "418 passed", true)?;
        let tester = self.turn(12, Role::Tester, 2, 2, "Check the empty and filled stores")?;
        self.tool(tester, "Bash", r#"{"command":"XDG_DATA_HOME=$(mktemp -d) frag crew ls"}"#, "no crew sessions", true)?;
        self.handoff(tester, "crew_test", json!({"result":"pass","evidence":"crew::ls 7 tests ✓; an empty and a filled store print the right lines"}))?;
        Ok(())
    }

    fn accept(&self, turn: Turn, ord: usize, all_done: bool) -> anyhow::Result<()> {
        let stat = ["2 files changed, 60 insertions(+), 3 deletions(-)",
            "2 files changed, 52 insertions(+), 2 deletions(-)", "1 file changed, 1 insertion(+)"][ord - 1];
        self.child(turn, "accepted", "", json!({"task_ord":ord,"snapshot":true,"files":if ord == 3 {1} else {2},
            "stat":stat,"all_done":all_done}))?;
        if !all_done {
            let next = &self.tasks[ord];
            self.add(turn.minute, EventInput { kind: "task_dispatched", role: Some(Role::Executor), task: Some(next.id),
                parent: None, text: "", payload: json!({"task_ord":ord+1,"try":1,"snapshot":false}) })?;
        }
        Ok(())
    }

    fn limit(&self) -> anyhow::Result<()> {
        self.system(13, "user", "kolko to zatial stalo?", Value::Null)?;
        let coordinator = self.turn(13, Role::Coordinator, 0, 1, "Answer the cost question")?;
        self.message(coordinator, "221k tok, 11 min. Task 2 presiel testami, Reviewer ho cita.")?;
        let reviewer = self.turn(14, Role::Reviewer, 2, 2, "Read the empty-store message and its test")?;
        self.child(reviewer, "paused", "Agy 5h limit reached, resets 16:40", Value::Null)?;
        Ok(())
    }

    fn alias(&self, alias: &Path, stage: &str) -> anyhow::Result<Value> {
        self.system(16, "role_changed", "", json!({"role":"reviewer","config":reviewer_config()}))?;
        let reviewer = self.turn(16, Role::Reviewer, 2, 2, "Review task 2")?;
        self.handoff(reviewer, "crew_review", json!({"verdict":"pass","evidence":"the empty-store message is printed and tested"}))?;
        self.accept(reviewer, 2, false)?;
        let executor = self.turn(17, Role::Executor, 3, 1, "Add the fcl alias")?;
        self.tool(executor, "commandExecution", "ls -a ~/.config/zsh", ".zshrc  aliases.zsh  env.zsh", true)?;
        let question = "aliases.zsh or .zshrc for alias fcl?";
        let is_question = matches!(stage, "question" | "list");
        let id = self.request(executor, "crew_ask", json!({"question":question,"options":OPTIONS}),
            if is_question { "waiting" } else { "answered" })?;
        self.child(executor, "question", question, json!(id))?;
        let coordinator = self.turn(17, Role::Coordinator, 0, 1, "Ask where to add the alias")?;
        self.child(coordinator, "ask_user", "not in your messages or the plan; asking you",
            json!({"question_id":id,"options":OPTIONS}))?;
        if is_question {
            return Ok(json!({"Question":{"id":id,"asking":{"role":"executor"},"text":ALIAS_QUESTION,"options":OPTIONS}}));
        }
        self.system(19, "answer", "aliases.zsh", json!({"question_id":id}))?;
        let executor = self.turn(19, Role::Executor, 3, 1, "Edit aliases.zsh")?;
        let permission = "apply_patch ~/.config/zsh/aliases.zsh, outside the folder";
        let id = self.request(executor, "permission", json!({"path":alias}), if stage == "approve" { "waiting" } else { "answered" })?;
        self.child(executor, "permission", permission, json!(id))?;
        if stage == "approve" {
            return Ok(json!({"Permission":{"id":id,"path":alias,"description":"apply_patch",
                "edit":{"tool":"apply_patch","patch":"+alias fcl='frag crew ls'"},"tracked":true,"remember_path":true}}));
        }
        self.add(20, EventInput { kind: "permission_answer", role: Some(Role::Executor), task: executor.task,
            parent: Some(executor.id), text: "Allowed", payload: json!(id) })?;
        self.child(executor, "tool_start", &json!([{"path":alias,"diff":"+alias fcl='frag crew ls'"}]).to_string(),
            json!({"name":"fileChange"}))?;
        let tester = self.turn(20, Role::Tester, 3, 1, "Run the alias")?;
        self.tool(tester, "Bash", r#"{"command":"zsh -ic \"type fcl\""}"#, "fcl is an alias for frag crew ls", true)?;
        self.handoff(tester, "crew_test", json!({"result":"pass","evidence":"the alias runs frag crew ls"}))?;
        let reviewer = self.turn(20, Role::Reviewer, 3, 1, "Review the alias")?;
        self.handoff(reviewer, "crew_review", json!({"verdict":"pass"}))?;
        self.accept(reviewer, 3, true)?;
        let coordinator = self.turn(21, Role::Coordinator, 0, 1, "Report the result")?;
        self.message(coordinator, "Hotovo. `frag crew ls` v cli.rs a crew/mod.rs, testy 418 ✓, alias fcl v ~/.config/zsh/aliases.zsh.\nTester nasiel 1 chybu (prazdny store), Executor ju opravil v druhom pokuse.\nNic nie je commitnute. Zmeny a undo po taskoch a suboroch su v tabe 3 (6 snapshots).\nmemory: zapisane “CLI lists print a line when empty”")?;
        Ok(Value::Null)
    }

    fn narrow(&self) -> anyhow::Result<Value> {
        self.system(2, "user", "nech hladanie / v TUI najde aj vedlajsie otazky (/btw, /side) a enter otvori rodicovsky prompt", Value::Null)?;
        let coordinator = self.turn(3, Role::Coordinator, 0, 1, "Route the search work")?;
        self.message(coordinator, "Brief hotovy. Akceptacia: testy, clippy 0.")?;
        let planner = self.turn(6, Role::Planner, 0, 1, NARROW_TITLE)?;
        self.child(planner, "plan", "Plan submitted", json!({"first":1,"last":5}))?;
        let reviewer = self.turn(24, Role::Reviewer, 3, 1, "Review the side question")?;
        self.handoff(reviewer, "crew_review", json!({"verdict":"revise","findings":["side question is not highlighted"]}))?;
        let coordinator = self.turn(24, Role::Coordinator, 0, 1, "Retry task 3")?;
        self.child(Turn { task: Some(self.tasks[2].id), ..coordinator }, "task_dispatched", "", json!({"task_ord":3,"try":2}))?;
        let executor = self.turn(25, Role::Executor, 3, 2, "Highlight the side question")?;
        self.patch(executor, "src/tui/app.rs", 14, 6)?;
        self.tool(executor, "commandExecution", "cargo test --offline tui::search", "1 failed", false)?;
        self.patch(executor, "src/tui/tests.rs", 8, 3)?;
        self.tool(executor, "commandExecution", "cargo test --offline tui::search", "38 passed", true)?;
        self.message(executor, "Side question highlighted; the test asserts it.")?;
        let command = "cargo install --offline --path .";
        let id = self.request(executor, "permission", json!({"command":command}), "waiting")?;
        self.child(executor, "permission", &format!("{command} · outside the sandbox · writes ~/.cargo/bin/frag"), json!(id))?;
        Ok(json!({"Permission":{"id":id,"path":null}}))
    }
}

// The list measures the full dialog, so include earlier history beyond the pictured turns.
fn seed_dialog_size(events: &Events<'_>, tokens: i64) -> anyhow::Result<()> {
    let chars: i64 = events.conn.query_row(
        "SELECT COALESCE(SUM(length(text)),0) FROM crew_events WHERE session_id=?1
         AND kind IN ('user','message','tool_start','subagent_start','snapshot_tool')",
        [events.sid], |row| row.get(0))?;
    let more = (tokens * 3 - chars).max(0) as usize;
    let report = "The check reproduced the issue in the isolated fixture. The workspace state was recorded before running the next check. ";
    let earlier = report.repeat(more.div_ceil(report.len()));
    for chunk in earlier.as_bytes()[..more].chunks(3000) {
        events.system(1, "message", std::str::from_utf8(chunk)?, Value::Null)?;
    }
    Ok(())
}

fn seed_crew(fx: &Fx, name: &str, folder: &Path, alias: &Path) -> anyhow::Result<String> {
    let narrow = name == "narrow" || name == "finished-search";
    let chat_sample = name == "chat";
    let changes = match name {
        "chat" => Changes::Off,
        "git" => Changes::Git,
        "stopped-sync" => Changes::Off,
        _ => Changes::Snapshots,
    };
    let approvals = if matches!(name, "route" | "plan" | "approvals") { Approvals::Auto } else { Approvals::Ask };
    let cfg = CrewConfig { changes, approvals, ..CrewConfig::default() };
    let paths = fx.app.ctx.paths.clone();
    let roles = Role::ALL.into_iter().map(|role| {
        let mut spec = role_config(role);
        if matches!(role, Role::Executor | Role::Tester) { spec.subagents = vec!["code-reviewer".into(), "test-runner".into()]; }
        (role, Some(spec))
    }).collect();
    let title = match name {
        "stopped-sync" => "Review: workspace sync before release",
        _ if narrow => NARROW_TITLE,
        _ => TITLE,
    };
    let extra = [alias.parent().unwrap().to_path_buf()];
    let engine = Engine::create_with_roles(Store::open(&paths.db)?, paths, cfg, Script::default(),
        NewCrew { title, goal: "", folder, preset: "default",
            extra: if changes == Changes::Snapshots { &extra } else { &[] }, bypass_confirmation: None }, roles)?;
    let sid = engine.id().to_owned();
    drop(engine);
    let conn = &fx.app.ctx.store.conn;
    let inputs = if name == "stopped-sync" {
        ["Check sync protocol", "Review workspace merge", "Check session restore", "Report release risks"]
            .map(|title| TaskInput { title: title.into(), details_md: "Inspect the workspace sync before release.".into(), verify_md: "Check the workspace tests.".into() }).into()
    } else if name == "route" { Vec::new() } else { design_tasks(narrow) };
    if !inputs.is_empty() { db::add_tasks(conn, &sid, &inputs)?; }
    let tasks = db::tasks(conn, &sid)?;
    let events = Events { conn, sid: &sid, tasks: &tasks };
    let mut row = db::crew(conn, &sid)?;
    let mut tracker: Tracker = serde_json::from_str(&row.tracker)?;
    let (status, current, ord, minutes, tokens, accepted, usage) = match name {
        "route" => ("running", Role::Planner, 0_usize, 2, 80, 0, [4, 76, 0, 0, 0]),
        "plan" | "approvals" => ("running", Role::Executor, 1, 3, 92, 0, [4, 88, 0, 0, 0]),
        "clarify" => ("running", Role::Executor, 1, 5, 116, 0, [5, 88, 23, 0, 0]),
        "chat" => ("done", Role::Coordinator, 0, 7, 44, 3, [8, 8, 12, 8, 8]),
        "console" => ("running", Role::Reviewer, 2, 10, 220, 1, [8, 88, 97, 17, 10]),
        "rate" => ("paused", Role::Reviewer, 2, 12, 224, 1, [9, 88, 97, 17, 13]),
        "model" => ("paused", Role::Reviewer, 2, 14, 225, 1, [10, 88, 97, 17, 13]),
        "roles" => ("paused", Role::Reviewer, 2, 13, 225, 1, [10, 88, 97, 17, 13]),
        "list" | "question" => ("waiting", Role::Executor, 3, 17, 235, 2, [12, 88, 100, 17, 18]),
        "approve" => ("waiting", Role::Executor, 3, 17, 238, 2, [12, 88, 103, 17, 18]),
        "diff" => ("running", Role::Coordinator, 0, 19, 249, 3, [14, 88, 105, 20, 22]),
        "done" | "new" | "preset" | "continue" | "git" => ("done", Role::Coordinator, 0, 19, 249, 3, [14, 88, 105, 20, 22]),
        "narrow" => ("waiting", Role::Executor, 3, 18, 378, 2, [14, 88, 192, 34, 50]),
        "finished-search" => ("done", Role::Coordinator, 0, 18, 381, 5, [14, 88, 195, 34, 50]),
        "stopped-sync" => ("stopped", Role::Coordinator, 0, 18, 96, 2, [4, 18, 40, 4, 30]),
        _ => unreachable!("missing screen fixture for {name}"),
    };
    let rate = matches!(name, "rate" | "roles" | "model");
    let list_child = matches!(name, "finished-search" | "stopped-sync");
    let working = status == "running" && !matches!(name, "plan" | "approvals" | "diff");
    let position = ord.checked_sub(1_usize).map(|i| tasks[i].id);
    for task in &tasks {
        let n = task.ord as usize;
        let passed = n <= accepted;
        let state = if passed { TaskStatus::Accepted } else if n == ord {
            if current == Role::Reviewer { TaskStatus::Reviewing }
            else if matches!(name, "plan" | "approvals") { TaskStatus::Pending }
            else { TaskStatus::Running }
        } else { TaskStatus::Pending };
        let tries = if n > ord.max(accepted) || matches!(name, "plan" | "approvals") { 0 } else if (narrow && n == 3) || (!narrow && n == 2) { 2 } else { 1 };
        db::status(conn, &sid, task.id, state)?;
        let test = (passed || n == ord && current == Role::Reviewer).then(|| json!({"result":"pass"}).to_string());
        let review = passed.then(|| json!({"verdict":"accept"}).to_string());
        if !narrow && !list_child && !chat_sample && n <= ord.max(accepted)
            && !matches!(name, "route" | "new" | "preset" | "continue" | "list")
        {
            track_task(&mut tracker, task, folder, alias, passed)?;
        }
        let stat = if matches!(name, "diff" | "git") {
            tracker.tasks.contains_key(&task.id).then(|| tracker.stat(task.id)).transpose()?.map(|stat| db::encode(&stat)).transpose()?
        } else if passed || n == ord && current == Role::Reviewer {
            let stats = ["2 files changed, 60 insertions(+), 3 deletions(-)",
                "2 files changed, 52 insertions(+), 2 deletions(-)", "1 file changed, 1 insertion(+)"];
            Some(json!({"files":[],"stat":stats[(n - 1).min(2)]}).to_string())
        } else { None };
        conn.execute("UPDATE crew_tasks SET tries=?2,test_json=?3,review_json=?4,diff_stat=?5 WHERE id=?1",
            params![task.id, tries, test, review, stat])?;
    }
    let waiting = if chat_sample {
        events.chat_sample()?;
        Value::Null
    } else if list_child {
        let prompts = if narrow { 4 } else { 3 };
        for prompt in 0..prompts { events.system(2 + prompt, "user", title, Value::Null)?; }
        Value::Null
    } else if narrow {
        events.narrow()?
    } else {
        events.route(name != "route")?;
        if !matches!(name, "route" | "plan" | "approvals") { events.clarify()?; }
        if ord > 1 || accepted > 0 { events.retry()?; }
        if rate || ord == 3 || accepted == 3 { events.limit()?; }
        if ord == 3 || accepted == 3 {
            row.roles.insert(Role::Reviewer, Some(reviewer_config()));
            db::set_role(conn, &sid, folder, Role::Reviewer, Some(&reviewer_config()))?;
            events.alias(alias, name)?
        } else { Value::Null }
    };
    if name == "model" {
        row.roles.insert(Role::Reviewer, Some(reviewer_config()));
        db::set_role(conn, &sid, folder, Role::Reviewer, Some(&reviewer_config()))?;
        events.system(16, "role_changed", "", json!({"role":"reviewer","config":reviewer_config()}))?;
        events.add(16, EventInput { kind: "paused", role: Some(Role::Reviewer), task: position,
            parent: None, text: "Paused by user", payload: Value::Null })?;
    }
    let list_tokens = match name {
        "list" => Some(234_000),
        "continue" | "new" | "preset" => Some(249_000),
        "finished-search" => Some(381_000),
        "stopped-sync" => Some(96_000),
        _ => None,
    };
    if let Some(tokens) = list_tokens { seed_dialog_size(&events, tokens)?; }
    let elapsed_to = match name {
        "rate" | "roles" => clock(14),
        "model" => clock(16),
        "list" | "question" => clock(17),
        "approve" => clock(19),
        "narrow" => clock(25),
        _ if status == "running" => crate::model::now_ms(),
        _ => clock(21),
    };
    let mut runtime: Value = serde_json::from_str(&row.runtime)?;
    let assignment = json!({"role":current,"task":position,"text":GOAL,"followup":false});
    runtime["queue"] = if status == "running" || status == "waiting" || name == "rate" { json!([assignment]) } else { json!([]) };
    runtime["status"] = json!(status);
    runtime["goal"] = json!(if narrow { NARROW_TITLE } else { GOAL });
    runtime["started_at"] = json!(elapsed_to - minutes * 60_000);
    runtime["tokens"] = json!(tokens * 1000);
    runtime["waiting"] = waiting;
    if rate && name != "model" {
        let reset = Local.from_local_datetime(&Local::now().date_naive().and_hms_opt(16, 40, 0).unwrap())
            .single().unwrap().timestamp_millis();
        runtime["limits"] = json!({"reviewer":reset});
        runtime["limit_pause"] = json!(true);
    }
    let mut context = serde_json::Map::new();
    for (i, role) in Role::ALL.into_iter().enumerate() {
        let state = if working && role == current { "running" } else { "idle" };
        conn.execute("UPDATE crew_roles SET status=?3,tokens_in=?4,native_id=?5 WHERE session_id=?1 AND role=?2",
            params![sid, role.to_string(), state, usage[i] * 1000,
                (role == Role::Reviewer && rate).then_some("4c1d77e0-0000-0000-0000-000000000000")])?;
        context.insert(role.to_string(), json!({"input":([8,22,41,9,12][i]),"window":100}));
    }
    runtime["role_context"] = Value::Object(context);
    conn.execute("UPDATE crews SET status=?2,runtime_json=?3,tracked_json=?4,roles_json=?5 WHERE session_id=?1",
        params![sid, status, db::encode(&runtime)?, db::encode(&tracker)?, db::encode(&row.roles)?])?;
    let age = match name { "finished-search" => 2 * 3_600_000, "stopped-sync" => 86_400_000, _ => 0 };
    conn.execute("UPDATE sessions SET updated_at=?2 WHERE id=?1", params![sid, crate::model::now_ms() - age])?;
    Ok(sid)
}

fn seed_list(fx: &Fx, folder: &Path, alias: &Path) -> anyhow::Result<(String, String)> {
    let store = &fx.app.ctx.store;
    let search = seed_crew(fx, "finished-search", folder, alias)?;
    seed_crew(fx, "stopped-sync", folder, alias)?;
    let titles = ["Fix the login redirect", "Compare two CSV exports", "Upgrade the web framework",
        "Services on this machine", "Guest category in the shop", "Document viewer for PDFs",
        "Disks behind a USB hub", "Browser extension settings", "Floating window for calls",
        "Tidy the shell prompt"];
    let home = &fx.app.ctx.paths.home;
    let mut browser = None;
    for i in 0..30 {
        let title = titles[i % titles.len()];
        let is_browser = i == 7;
        let cwd = if is_browser { home.clone() }
            else { home.join(["Work", "Projects/shop", "Projects/site", "notes"][i % 4]) };
        let id = if is_browser { "7a3f9c2e".into() } else { format!("native-{i:02}") };
        // The reference repeats 3/4/5 days out of order. Feed descending recency
        // so the real Last active sort preserves its row order.
        let age_hours = if i < 9 { 73 + i as i64 * 6 } else { (i as i64 + 7) * 24 };
        let ts = crate::model::now_ms() - age_hours * 3_600_000;
        let prompts = if is_browser { 29 } else { 3 + (i * 7) % 40 };
        let meta = SegmentMeta { title: Some(title.into()), cwd: Some(cwd.to_string_lossy().into_owned()),
            model: Some("opus".into()), effort: Some("high".into()), started_at: Some(ts), last_activity_at: Some(ts),
            ..SegmentMeta::default() };
        let segment = store.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: &id,
            transcript_path: &format!("/fixture/{id}.jsonl"), cwd: &cwd.to_string_lossy(), meta: &meta })?;
        let mut items = Vec::new();
        let dialog_k = 1 + (i * 5) % 60;
        let chars_per_reply = (dialog_k * 2300 - prompts * title.len()) / prompts;
        for n in 0..prompts {
            let mut prompt = item(&format!("{n}-user"), ItemKind::User, title, true);
            prompt.ts = Some(ts);
            items.push(prompt);
            let observations = "The current settings reproduce the issue. Verified the expected behaviour with a local fixture. ";
            items.push(item(&format!("{n}-reply"), ItemKind::Assistant,
                &observations.repeat(chars_per_reply.div_ceil(observations.len()))[..chars_per_reply], false));
        }
        store.insert_items(&segment, &items)?;
        store.refresh_segment_stats(&segment)?;
        let sid = store.ensure_session_for_segment(&segment)?;
        if is_browser { browser = Some(sid); }
    }
    let counts = store.view_counts_for_workspace(Some("personal"))?;
    for (index, (total, count)) in [174, 7, 58].into_iter().zip(counts).enumerate() {
        for _ in count..total {
            let sid = store.create_session("Earlier fixture session", &home.join("Work").to_string_lossy(), "external")?;
            store.conn.execute("UPDATE sessions SET updated_at=0,status=?2,hidden=?3 WHERE id=?1",
                params![sid, if index == 1 { "archived" } else { "active" }, (index == 2).then_some("one-shot")])?;
        }
    }
    Ok((search, browser.unwrap()))
}

fn select(app: &mut App, sid: &str) {
    app.reload();
    assert!(app.selected().is_some(), "expected populated session list");
    for _ in 0..app.list_rows.len() {
        if app.selected().is_some_and(|row| row.id == sid) { return; }
        app.on_key(code(KeyCode::Down));
    }
    panic!("fixture session {sid} not in the list");
}

fn open_screen(fx: &mut Fx, name: &str, sid: &str, list: Option<&(String, String)>) -> anyhow::Result<&'static str> {
    let app = &mut fx.app;
    let key = |app: &mut App, value| app.on_key(code(value));
    select(app, sid);
    match name {
        "list" => return Ok("! 3/3 question"),
        "new" | "new-agent" | "preset" | "routing" | "folder" | "track" | "title" => {
            select(app, &list.unwrap().0);
            app.cwd = if name == "folder" { "~" } else { "~/Projects/frag" }.into();
            app.on_key(ch('n'));
            type_str(app, TITLE);
            if name == "title" {
                app.on_paste(&format!(" {}界e\u{301}", "long title ".repeat(18)));
                return Ok("界");
            }
            if name == "folder" {
                key(app, KeyCode::Down);
                app.on_paste("/Projects/fr");
                settle_folder(app);
                key(app, KeyCode::Down);
                return Ok("Complete");
            }
            settle_folder(app);
            for _ in 0..2 { key(app, KeyCode::Down); }
            key(app, KeyCode::Left); // The design shows snapshots picked manually.
            key(app, KeyCode::Down);
            if name == "track" {
                app.on_paste("~/.config/z");
                settle_folder(app);
                key(app, KeyCode::Down);
                return Ok("~/.config/zsh");
            }
            type_str(app, "~/.config/zsh");
            key(app, KeyCode::Esc);
            for _ in 0..3 { key(app, KeyCode::Down); }
            if name == "routing" {
                key(app, KeyCode::Right);
                return Ok("fixed roles");
            }
            if name == "preset" {
                app.on_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
                type_str(app, "frag");
            }
            if name == "new-agent" {
                for _ in 0..2 { key(app, KeyCode::Down); }
                settle_catalogs(app);
                app.on_key(ch('a'));
                return Ok("Agent for");
            }
            return Ok(if name == "preset" { "Save roles as preset" } else { "New session" });
        }
        "continue" => {
            select(app, &list.unwrap().1);
            key(app, KeyCode::Enter);
            for _ in 0..5 { key(app, KeyCode::Up); }
            type_str(app, "~/.config/browser");
            key(app, KeyCode::Esc);
            for _ in 0..4 { key(app, KeyCode::Down); }
            return Ok("Continue as crew");
        }
        _ => key(app, KeyCode::Enter),
    }
    assert!(matches!(app.screen, Screen::Console(_)));
    settle_catalogs(app);
    let panel = |app: &mut App, tab| {
        key(app, KeyCode::Tab);
        app.on_key(ch(tab));
    };
    let sidebar_role = |app: &mut App, steps| {
        key(app, KeyCode::Tab);
        for _ in 0..steps { app.on_key(ch('r')); }
        key(app, KeyCode::Tab);
    };
    let marker = match name {
        "approvals" => {
            sidebar_role(app, 2);
            panel(app, '2');
            key(app, KeyCode::Tab);
            type_str(app, "/approvals");
            key(app, KeyCode::Enter);
            key(app, KeyCode::Down);
            "/approvals · now auto"
        }
        "plan" | "levels" => { sidebar_role(app, 2); panel(app, '2'); "Plan v1" }
        "diff" | "git" => {
            sidebar_role(app, 2);
            panel(app, '3');
            settle_diff(app);
            for _ in 0..if name == "diff" { 7 } else { 3 } { key(app, KeyCode::Down); }
            settle_diff(app);
            if name == "diff" { app.on_key(ch('u')); "Confirm changes" } else { "m Merge" }
        }
        "rate" => {
            sidebar_role(app, 4);
            "Reviewer paused · rate limit"
        }
        "model" | "roles" => {
            // A role's model catalog belongs to its current agent. The model frame uses
            // the reviewer after the agent change, with the crew paused for inspection.
            panel(app, '4');
            for _ in 0..4 { key(app, KeyCode::Down); }
            app.on_key(ch(if name == "model" { 'm' } else { 'a' }));
            if name == "model" { "Model for Reviewer · Claude" } else { "Agent for Reviewer" }
        }
        "approve" | "narrow" => {
            sidebar_role(app, 2);
            "Approval · Executor"
        }
        "question" => {
            sidebar_role(app, 2);
            "Executor asks · via Coordinator"
        }
        "route" => { sidebar_role(app, 2); "Planning" }
        "clarify" => { sidebar_role(app, 2); "Executing 1/3" }
        "console" => { sidebar_role(app, 2); "Reviewing 2/3" }
        "panes" => {
            sidebar_role(app, 2);
            app.tick_live(crate::model::now_ms() + 4 * 60_000);
            "nothing is tracked"
        }
        "message" => {
            app.on_paste(&format!("First line\n{}界e\u{301}", "wrapped text ".repeat(24)));
            "Message"
        }
        "message-commands" => {
            type_str(app, "/");
            "Commands"
        }
        "message-mentions" => {
            let folder = fx.dir.path().join("Projects/frag");
            fs::write(folder.join("planner-notes.md"), "")?;
            fs::write(folder.join(".env.planner"), "protected")?;
            type_str(app, "@plan");
            wait_until("message files", || {
                let Screen::Console(console) = &mut app.screen else { return false; };
                !console.poll_message(&app.ctx).unwrap()
            });
            "Roles and files"
        }
        "message-image" => {
            let image = fx.dir.path().join("Projects/frag/preview.gif");
            fs::write(&image, b"GIF89a\x4d\x04\x8d\0")?;
            app.on_paste(image.to_str().unwrap());
            "[image 1 · 1101x141]"
        }
        name if name.starts_with("message-") => {
            let cmd = name.strip_prefix("message-").unwrap();
            type_str(app, &format!("/{cmd}"));
            key(app, KeyCode::Enter);
            if cmd == "subagents" {
                key(app, KeyCode::Enter);
                return Ok("Subagents for Planner");
            }
            match cmd {
                "changes" => "/changes", "questions" => "/questions", "routing" => "/routing", "preset" => "/preset",
                "role" => "/role", "agent" => "/agent", "undo" => "/undo", "fix" => "/fix",
                _ => unreachable!(),
            }
        }
        "done" => { sidebar_role(app, 2); "✓ Done" }
        "chat" => "Both layouts keep",
        _ => unreachable!(),
    };
    Ok(marker)
}

#[test]
fn every_text_input_places_a_terminal_cursor_and_accepts_paste() -> anyhow::Result<()> {
    let cases = [
        "title", "folder", "track", "preset", "new bypass", "new picker",
        "search", "rename", "delete", "pull folder", "publish topics", "settings preset",
        "settings picker", "message", "answer", "command", "console preset", "console picker",
        "console bypass", "undo", "discard",
    ];
    let down = |app: &mut App, count| { for _ in 0..count { app.on_key(code(KeyCode::Down)); } };
    let ctrl_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
    for name in cases {
        let mut fixture = fx();
        let app = &mut fixture.app;
        app.cwd = "~".into();
        match name {
            "title" | "folder" | "track" | "preset" | "new bypass" | "new picker" => {
                app.on_key(ch('n'));
                match name {
                    "folder" => down(app, 1),
                    "track" => down(app, 3),
                    "preset" => app.on_key(ctrl_s),
                    "new bypass" => {
                        crew_dialog(app).approvals = Approvals::Bypass;
                        app.on_key(code(KeyCode::Enter));
                    }
                    "new picker" => { down(app, 8); app.on_key(ch('a')); }
                    _ => {}
                }
            }
            "search" => app.on_key(ch('/')),
            "rename" => app.on_key(ch('e')),
            "delete" => { app.on_key(ch('d')); app.on_key(code(KeyCode::Tab)); }
            "pull folder" => {
                app.cwd = "/work/alpha".into();
                add_remote_ws(app, "fixture", "https://hub.example.com", "rw");
                seed_remote_session_cache(&app.ctx.store, "fixture", "remote", "Shared", "rw", "alice", None, None, Vec::new());
                app.on_key(ch('w'));
                app.on_key(code(KeyCode::Enter));
                app.on_key(code(KeyCode::Tab));
            }
            "publish topics" => {
                seed_memory_notes(&fixture);
                let app = &mut fixture.app;
                add_remote_ws(app, "fixture", "https://hub.example.com", "rw");
                open_memory_tab(app);
                select_settings_entry(app, "gotchas/clippy.md");
                app.on_key(ch('S'));
                app.on_key(code(KeyCode::Tab));
            }
            "settings preset" | "settings picker" => {
                app.ctx.cfg.crew.presets.insert("mine".into(), Default::default());
                open_roles_tab(app);
                if name == "settings preset" {
                    select_settings_entry(app, "mine");
                    app.on_key(ch('r'));
                } else {
                    select_settings_entry(app, "Planner default");
                    app.on_key(ch('a'));
                }
            }
            "undo" | "discard" => {
                let folder = fixture.dir.path().join("repo");
                let alias = fixture.dir.path().join(".config/zsh/aliases.zsh");
                seed_repo(&folder, &alias)?;
                fixture.app.ctx.store = Store::open(&fixture.app.ctx.paths.db)?;
                let screen = if name == "undo" { "diff" } else { "git" };
                let sid = seed_crew(&fixture, screen, &folder, &alias)?;
                open_screen(&mut fixture, screen, &sid, None)?;
                if name == "discard" { fixture.app.on_key(ch('d')); }
            }
            _ => {
                let (sid, _) = crew_fixture(&mut fixture, "Cursor fixture")?;
                if matches!(name, "answer" | "command") {
                    crew_wait(&fixture, &sid, json!({"User":{"id":0,"continuation":{"role":"coordinator","task":null,"text":"Go","followup":false}}}),
                        ("ask_user", "Confirm scope?", json!({"options":null})))?;
                }
                let app = &mut fixture.app;
                select(app, &sid);
                app.on_key(code(KeyCode::Enter));
                match name {
                    "command" => app.on_key(code(KeyCode::F(4))),
                    "console preset" | "console picker" => {
                        app.on_key(code(KeyCode::Tab));
                        app.on_key(ch('4'));
                        app.on_key(if name == "console preset" { ctrl_s } else { ch('a') });
                    }
                    "console bypass" => {
                        app.on_paste("/approvals bypass");
                        app.on_key(code(KeyCode::Enter));
                    }
                    _ => {}
                }
            }
        }
        let app = &mut fixture.app;
        for (w, h) in SIZES {
            let frame = render_terminal(app, w, h);
            assert!(frame.backend().cursor_visible(), "{name} at {w}x{h}\n{}", buffer_text(frame.backend().buffer()));
        }
        app.on_paste("界e\u{301}");
        for (w, h) in SIZES {
            let mut frame = render_terminal(app, w, h);
            assert!(frame.backend().cursor_visible(), "{name} after paste at {w}x{h}\n{}", buffer_text(frame.backend().buffer()));
            let cursor = frame.get_cursor_position()?;
            assert_eq!(frame.backend().buffer()[(cursor.x.saturating_sub(1), cursor.y)].symbol(), "e\u{301}",
                "{name} at {w}x{h}, cursor at {cursor:?}\n{}", buffer_text(frame.backend().buffer()));
        }
    }
    Ok(())
}

fn assert_protected_branch_notice(app: &mut App, width: u16, height: u16) {
    app.on_key(ch(']'));
    let details = render(app, width, height);
    assert!(details.contains("not committed: .env (protected)"), "{width}x{height}\n{details}");
    app.on_key(ch('['));
}

fn capture_style_runs(buffer: &ratatui::buffer::Buffer) -> String {
    let width = usize::from(buffer.area.width);
    let mut out = String::from("row\tstart\tend (exclusive)\tfg\tbg\tmodifiers\ttext\n");
    for (y, row) in buffer.content.chunks_exact(width).enumerate() {
        let mut start = 0;
        while start < row.len() {
            let cell = &row[start];
            let end = start + row[start..].iter().take_while(|other|
                (other.fg, other.bg, other.modifier) == (cell.fg, cell.bg, cell.modifier)).count();
            let text = row[start..end].iter().map(|cell| cell.symbol()).collect::<String>();
            if !text.trim().is_empty() || cell.bg != ratatui::style::Color::Reset {
                writeln!(out, "{y}\t{start}\t{end}\t{:?}\t{:?}\t{:?}\t{text}", cell.fg, cell.bg, cell.modifier).unwrap();
            }
            start = end;
        }
    }
    out
}

#[test]
#[ignore = "writes design comparison artifacts under target/screens"]
fn capture_crew_design_screens() -> anyhow::Result<()> {
    let worktree = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = worktree.join("target/screens");
    fs::create_dir_all(&output)?;
    for name in SCREENS {
        let dir = tempfile::Builder::new().prefix(".crew-screen-").tempdir_in(worktree)?;
        let dir_path = dir.path();
        let paths = Paths::with_home(dir_path);
        paths.ensure()?;
        let folder = dir_path.join("Projects/frag");
        let alias = dir_path.join(".config/zsh/aliases.zsh");
        seed_repo(&folder, &alias)?;
        fs::create_dir_all(paths.config_dir.join("agents"))?;
        fs::create_dir_all(paths.config_dir.join("roles"))?;
        for name in ["Explore", "code-reviewer", "test-runner"] {
            fs::write(paths.config_dir.join("agents").join(format!("{name}.md")),
                format!("---\ndescription: {name}\n---\n"))?;
        }
        fs::write(paths.config_dir.join("roles/reviewer.md"), "Check each task against its plan.\n")?;
        let config = Config::default();
        let ctx = Ctx { store: Store::open(&paths.db)?, paths, cfg: config };
        let mut fx = Fx { app: App::with_cwd(ctx, "~/Projects/frag".into()), dir,
            claude_sid: String::new(), mixed_sid: String::new() };
        fx.app.crew_mock = Some(Script::default());
        let fake = crew_catalog_fixture(&mut fx);
        let mut catalogs = fake.catalogs.lock().unwrap();
        for (agent, id) in [(AgentKind::Codex, "gpt-6.2-sol"), (AgentKind::Agy, "gemini-4-hydrogen")] {
            let model = &mut catalogs.get_mut(&agent).unwrap()[0];
            model.id = id.into();
            model.name = id.into();
            model.resolved = id.into();
        }
        drop(catalogs);
        let (claude, codex, agy) = match name {
            "clarify" | "route" | "plan" | "approvals" | "new" | "continue" | "preset" => (0.31, 0.64, 0.12),
            "console" => (0.33, 0.66, 0.12),
            "panes" => (0.78, 0.0, 0.93),
            "rate" | "roles" | "model" => (0.33, 0.66, 1.0),
            _ => (0.37, 0.66, 1.0),
        };
        for (agent, quota) in [(AgentKind::Claude, claude), (AgentKind::Codex, codex), (AgentKind::Agy, agy)] {
            fake.set(agent, Ok(quota));
        }
        let now = crate::model::now_ms();
        *fake.resets_at_ms.lock().unwrap() = [Some(now + 135 * 60_000), Some(now + 3 * 86_400_000)];
        fake.weekly.lock().unwrap().extend([(AgentKind::Claude, 0.66), (AgentKind::Codex, 0.41)]);
        if name == "panes" { fake.set(AgentKind::Codex, Err("rate limited (429)")); }
        let folder = fx.dir.path().join("Projects/frag");
        // Some screens reuse the crew of another one.
        let seed = match name {
            "panes" | "message" => "console",
            "message-undo" => "done",
            name if name.starts_with("message-") => "console",
            "new-agent" | "routing" | "folder" | "track" | "title" => "new",
            "levels" => "plan",
            name => name,
        };
        let sid = seed_crew(&fx, seed, &folder, &alias).with_context(|| format!("seed {name}"))?;
        if name == "panes" {
            let conn = &fx.app.ctx.store.conn;
            db::set_role(conn, &sid, &folder, Role::Tester, None)?;
            conn.execute("UPDATE crews SET changes_mode='off',roles_json=json_set(roles_json,'$.tester',json('null')) WHERE session_id=?1", [&sid])?;
        }
        if name == "levels" {
            let conn = &fx.app.ctx.store.conn;
            let tasks = db::tasks(conn, &sid)?;
            let levels: serde_json::Map<_, _> = tasks.iter().zip(["simple", "normal", "hard"])
                .map(|(task, level)| (task.id.to_string(), json!(level))).collect();
            conn.execute("UPDATE crews SET runtime_json=json_set(runtime_json,'$.levels',json(?2)) WHERE session_id=?1",
                params![sid, db::encode(&levels)?])?;
            let turn = db::event(conn, &sid, EventInput { kind: "turn", role: Some(Role::Executor), task: Some(tasks[0].id),
                parent: None, text: "Look up the command", payload: json!({"agent":"claude","model":"","effort":"low","level":"simple"}) })?;
            db::event(conn, &sid, EventInput { kind: "role_model", role: Some(Role::Executor), task: Some(tasks[0].id),
                parent: Some(turn), text: "", payload: json!({"model":"claude-haiku-5-5"}) })?;
        }
        let list = matches!(name, "list" | "new" | "new-agent" | "preset" | "continue" | "routing" | "folder" | "track" | "title");
        if name == "continue" {
            fx.app.ctx.cfg.crew.snapshot_max_files = 4;
            // Keep the mock home inside the worktree and prevent Git from treating
            // the enclosing worktree as this native session's repository.
            fs::write(fx.dir.path().join(".git"), "gitdir: absent-native-repository\n")?;
            for i in 0..5 { fs::write(fx.dir.path().join(format!("browser-{i}.txt")), "Browser fixture")?; }
            fx.app.ctx.cfg.agents.claude.default_model = "opus".into();
            fx.app.ctx.cfg.agents.claude.default_effort = "high".into();
            let mut roles = std::collections::BTreeMap::new();
            roles.insert(Role::Executor, "claude:opus:high".into());
            fx.app.ctx.cfg.crew.presets.insert("default".into(), roles.clone());
            fx.app.ctx.cfg.crew.presets.insert("frag".into(), roles);
        }
        let list = list.then(|| seed_list(&fx, &folder, &alias)).transpose()?;
        let marker = open_screen(&mut fx, name, &sid, list.as_ref())?;
        if matches!(name, "new" | "preset" | "continue" | "routing" | "folder" | "track" | "title") {
            settle_catalogs(&mut fx.app);
            settle_folder(&mut fx.app);
        }
        if name == "continue" {
            wait_until("browser folder size", || {
                let app = &mut fx.app;
                let Some(Dialog::CrewNew(form)) = &mut app.dialog else { return false; };
                form.poll_size(&app.ctx);
                form.size_state().1.is_some()
            });
        }
        let chat = name == "chat";
        if chat || matches!(name, "route" | "done") {
            let folded = render(&mut fx.app, 160, 40);
            fx.app.on_key(code(KeyCode::Tab));
            if chat {
                assert!(folded.contains("▸ 2 steps · 2 tools") && folded.contains("▸ 3 steps · 1 read, 2 commands · running Bash…"), "{folded}");
                fx.app.on_key(code(KeyCode::Home));
                // Open the Coordinator and Executor groups, then the first Bash result.
                for down in [1, 5, 2] {
                    for _ in 0..down { fx.app.on_key(code(KeyCode::Down)); }
                    fx.app.on_key(code(KeyCode::Enter));
                    render_buffer(&mut fx.app, 160, 40);
                }
            } else {
                // Show the Planner's nested reads or the Executor's approved patch in the capture.
                let (summary, up) = if name == "route" { ("▸ 12 steps", 1) } else { ("▸ 2 steps · 1 approval, 1 tool", 5) };
                assert!(folded.contains(summary), "{folded}");
                for _ in 0..up { fx.app.on_key(code(KeyCode::Up)); }
                fx.app.on_key(code(KeyCode::Enter));
            }
            fx.app.on_key(code(KeyCode::End));
            fx.app.on_key(code(KeyCode::Tab));
        }
        for (width, height) in SIZES {
            // Each approval starts unread at the captured size.
            if matches!(name, "approve" | "narrow") && let Screen::Console(console) = &mut fx.app.screen {
                console.start_approval_capture();
            }
            let stem = format!("{name}-{width}x{height}");
            if chat {
                render_buffer(&mut fx.app, width, height);
                fx.app.on_key(code(KeyCode::Tab));
                fx.app.on_key(code(KeyCode::End));
                fx.app.on_key(code(KeyCode::Tab));
            }
            let mut terminal = render_terminal(&mut fx.app, width, height);
            let cursor = terminal.backend().cursor_visible().then(|| terminal.get_cursor_position().unwrap());
            let buffer = terminal.backend().buffer();
            let screen = buffer_text(buffer);
            if matches!(name, "folder" | "track" | "title" | "message" | "preset" | "question" | "model" | "diff") {
                assert!(cursor.is_some(), "{stem} missing input cursor\n{screen}");
            }
            if matches!(name, "approve" | "question" | "rate" | "approvals" | "model" | "narrow") {
                let footer = screen.lines().last().unwrap_or_default();
                let help = if matches!(name, "question" | "model") { "F1 Keys" } else { "? Keys" };
                assert!(footer.contains("esc") && footer.contains(help), "{stem}: {footer}");
            }
            if name == "approvals" {
                assert!(screen.contains("▌ 2 ask"), "{stem}");
            }
            if name == "approve" && height == 8 {
                assert!(screen.contains("←→ Choose") && screen.contains("enter Confirm") && !screen.contains("+alias fcl='frag crew ls'"), "{stem}");
            }
            if (width, height) == (160, 40) {
                assert!(screen.contains(marker), "{stem} missing {marker:?}\n{screen}");
                match name {
                    "approve" => {
                        for text in ["apply_patch ~/.config/zsh/aliases.zsh  +1", "tracked by snapshots",
                            "+alias fcl='frag crew ls'", "Always for this path"] {
                            assert!(screen.contains(text), "{stem} missing {text:?}");
                        }
                    }
                    "question" => {
                        assert!(screen.contains("! asks you") && screen.contains("not in your messages or the plan; asking you"), "{stem}");
                    }
                    "rate" => assert!(screen.contains("Agy · 5h 100% · task 2, try 2"), "{stem}"),
                    "model" => {
                        let description_column = |description: &str| screen.lines().find_map(|line| line.find(description)
                            .map(|column| unicode_width::UnicodeWidthStr::width(&line[..column])));
                        assert_eq!(description_column("a good reviewer"), description_column("strongest, uses more quota"), "{stem}");
                        assert!(description_column("a good reviewer").is_some(), "{stem}");
                    }
                    _ => {}
                }
            }
            if name.starts_with("message-") {
                assert!(screen.contains(marker), "{stem} missing {marker:?}\n{screen}");
                assert!(cursor.is_some(), "{stem} missing message cursor\n{screen}");
            }
            let expected: &[&str] = match (name, width, height) {
                ("diff", _, _) => &["Undo task 3", "aliases.zsh", "t3-before", "Restore the file", "type undo"],
                ("git", _, _) => &["Session branch", "2 commits on feat/crew", "m Merge", "k Keep", "d Discard"],
                ("plan", 160, 40) => &["used memory and history", "Context  memory:", "history: frag ls flags",
                    "Subagent  Explore", "Each task: Executor", "Add crew ls"],
                ("route", 160, 40) => &["routed: plan first", "no task yet", "src/cli.rs:200–259"],
                ("levels", 160, 40) => &["simple", "normal", "hard", "Claude", "low"],
                ("routing", _, _) => &["Routing", "fixed roles"],
                ("levels", _, _) => &["Plan", "simple"],
                ("plan", _, _) => &["Plan"],
                ("clarify", 160, 40) => &["from memory", "approvals auto → ask"],
                ("panes", 160 | 120, 30 | 40) => &["Tester ─", "─ off", "Tracked   nothing is tracked", "CL 5h ", " 78%", " 4m ",
                    "CX unavailable · rate limited (429)"],
                ("new-agent" | "roles", _, 16..) => &["Claude", "7d ", " · now"],
                ("model", 60.., _) => &["5h 33%  7d 66% · now"],
                ("model", ..) => &["7d 66% · now"],
                ("chat", 160, 40) => &["Planner", "Executor",
                    "Tester", "Reviewer", "▸ thinking", "  ❯ Yes, include 50 columns.", "▾ Bash", "make contrast", "docs/終"],
                ("chat", _, _) => &["│  Both layouts keep"],
                ("console", 160, 40) => &["the Tester’s failure", "task 2 ✓ passed"],
                ("done", 160, 40) => &["outside the repo · tracked by snapshots", "all tasks done"],
                ("list", 160, 40) => &["! 1 in bg needs you", "■ 2/4 stopped"],
                ("continue", 160, 40) => &["Folder      ~"],
                ("folder", _, _) => &["~/Projects/frag", "feat/crew", "Complete"],
                ("track", _, _) => &["~/.config/zsh", "Complete"],
                ("title" | "message", _, _) => &["界"],
                ("message-commands", _, _) => &["/changes", "Track changes"],
                ("message-changes", _, _) => &["snapshots", "current"],
                ("message-questions", _, _) => &["ask", "current"],
                ("message-routing", _, _) => &["auto", "current"],
                ("message-preset", _, _) => &["default", "current"],
                ("message-role", _, _) => &["Planner"],
                ("message-agent", _, _) => &["Coordinator", "Claude"],
                ("message-subagents", _, _) => &["Explore"],
                ("message-mentions", 160, 40) => &["@planner", "planner-notes.md"],
                _ => &[],
            };
            for part in expected { assert!(screen.contains(part), "{stem} missing {part:?}\n{screen}"); }
            if name == "console" && width >= 100 && height >= 24 {
                for role in Role::ALL { assert!(screen.contains(&format!("▌ {} ─", crate::tui::crew_state::role_name(role))), "{stem}: five roles fit\n{screen}"); }
            }
            if name == "git" {
                assert!(!screen.contains("fixture protected file") && !screen.trim_end().ends_with("esc B"), "{stem}\n{screen}");
                assert_protected_branch_notice(&mut fx.app, width, height);
            }
            if name == "diff" {
                assert!(!screen.contains("waiting"), "{stem}\n{screen}");
            }
            if name == "plan" && (width, height) == (160, 40) {
                assert!(screen.contains("task 1 is next"));
                assert!(styled_text(buffer, "frag crew ls in cli.rs", crate::tui::theme::bold()));
            }
            let mut text = screen.lines().map(str::trim_end).collect::<Vec<_>>().join("\n");
            text.push('\n');
            fs::write(output.join(format!("{stem}.txt")), text)?;
            if let Some(cursor) = cursor {
                fs::write(output.join(format!("{stem}.cursor.txt")), format!("{} {}\n", cursor.x, cursor.y))?;
            }
            fs::write(output.join(format!("{stem}.styles.tsv")), capture_style_runs(buffer))?;
            if chat {
                fx.app.on_key(code(KeyCode::Tab));
                fx.app.on_key(code(KeyCode::Home));
                fx.app.on_key(code(KeyCode::Tab));
                let mut seen = String::new();
                // Capture all pages at compact sizes, through the Message box's page keys.
                for page in 1..=64 {
                    let buffer = render_buffer(&mut fx.app, width, height);
                    let text = buffer_text(&buffer);
                    if seen.ends_with(&text) { break; }
                    seen.push_str(&text);
                    let page_stem = format!("{stem}-page-{page:02}");
                    fs::write(output.join(format!("{page_stem}.txt")), &text)?;
                    fs::write(output.join(format!("{page_stem}.styles.tsv")), capture_style_runs(&buffer))?;
                    fx.app.on_key(code(KeyCode::PageDown));
                }
                for part in ["Check the display", "display width", "✓ 3 turns", "▾ Bash", "make contrast", "thinking", "and 👩‍💻"] {
                    assert!(seen.contains(part), "{stem} missing {part:?} across its pages\n{seen}");
                }
            }
            if matches!(name, "new" | "continue") {
                crew_dialog(&mut fx.app).starting = true;
                let pending = render_buffer(&mut fx.app, width, height);
                crew_dialog(&mut fx.app).starting = false;
                let text = buffer_text(&pending);
                assert!(text.contains("starting…") && text.contains("esc Close"), "{stem}\n{text}");
                let text = text.lines().map(str::trim_end).collect::<Vec<_>>().join("\n");
                fs::write(output.join(format!("{stem}-starting.txt")), format!("{text}\n"))?;
                fs::write(output.join(format!("{stem}-starting.styles.tsv")), capture_style_runs(&pending))?;
            }
        }
        for width in 0..=50 {
            for height in 0..=8 {
                render_buffer(&mut fx.app, width, height);
            }
        }
    }
    Ok(())
}
