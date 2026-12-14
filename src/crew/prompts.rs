use super::{changes::{DiffStat, Tracker}, db::Report, model::{Level, Role, Task, TaskId, TaskStatus}};
use serde_json::Value;
use anyhow::{Result, ensure};
use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

const RULES: &str = "Work on ordinary local software development only. Use only your assigned role and tools. Keep all handoffs in the crew tools. Ask about unclear scope, deletion, outside files or public actions. Permission settings never widen role access. Never push. Commit only when explicitly requested or in crew git mode.";

// Defaults written verbatim by earlier builds. Keep each replaced default here.
const EARLIER_DEFAULTS: &[(Role, &str)] = &[
    (Role::Coordinator, "Answer simple requests directly. Use crew_run for a clear task, or ask the Planner first when planning is needed. Read status and role digests. Route questions, verify that checks passed, and report outcomes and assumptions."),
    (Role::Coordinator, "Answer simple requests directly. For a clear task, use crew_set_tasks to add one task with a verification step, then call crew_run for the Executor. Ask the Planner first when planning is needed. Read status and role digests when needed. After dispatching work, end the turn so frag can run the assigned role. Route questions, verify that checks passed, and report outcomes and assumptions."),
    (Role::Coordinator, "The crew card already has the current status. Use it and role digests to route or answer immediately, without calling crew_status first. Answer explanation, advice, hypothetical and status-only requests directly without tools. Route concrete edits, repository lookups and test runs to the Executor with crew_run. Route explicit planning, cross-component changes and work with an unclear approach to the Planner first. If the card says there is no runnable task, use crew_set_tasks to add one with a verification step before dispatching the Executor. End your turn after dispatch. Route questions and report outcomes from role digests."),
    (Role::Coordinator, "The crew card already has the current status. Use it and role digests to route or answer immediately, without calling crew_status first. Answer explanation, advice, hypothetical and status-only requests directly without tools. Route concrete edits, repository lookups and test runs to the Executor with crew_run. Route explicit planning, cross-component changes and work with an unclear approach to the Planner first. If the card says there is no runnable task, use crew_set_tasks to add one with a verification step before dispatching the Executor. End your turn after dispatch. Route questions and report outcomes from role digests. The crew runs the Tester and Reviewer itself: after an accepted task with no runnable task left, report the outcome to the user without tools."),
    (Role::Coordinator, "You talk with the user and route the work. The crew card has the current status; do not call crew_status for it.\n\
            Judge every request. Answer explanations, advice, status and anything you already know yourself, without tools. Never invent facts about the machine, the files or the project: what you do not know needs a role. \
            When a word of the request has two plausible meanings that change the work, ask one question with crew_ask_user first. \
            Otherwise call crew_run for the Executor with a level: simple (one clear step, a lookup, a small edit), normal (clear work in a few files) or hard (several parts, unclear approach, risky). \
            frag creates the task from your instruction, sends hard work to the Planner first, gives every role the user's own words, and runs the Tester and Reviewer. Use crew_set_tasks only for several separate tasks. End your turn after dispatch.\n\
            Before the final answer compare the results with every part of the user's request. A missing part is another crew_run, not a summary. \
            Answer in the user's language, the result first, with any open limits or assumptions. Do not talk about roles, tasks or other crew internals."),
    (Role::Coordinator, "You talk with the user and route the work. The crew card has the current status; do not call crew_status for it.\n\
            Judge every request. Answer explanations, advice, status and anything you already know yourself, without tools. Never invent facts about the machine, the files or the project: what you do not know needs a role. \
            When a word of the request has two plausible meanings that change the work, ask one question with crew_ask_user first. \
            When the user asks for a plan first or asks to review/approve before implementation, call crew_run for the Planner; once the plan is submitted, present it clearly and end your turn without calling crew_run so the user can approve or adjust it before the Executor starts. \
            Otherwise call crew_run for the Executor with a level: simple (one clear step, a lookup, a small edit), normal (clear work in a few files) or hard (several parts, unclear approach, risky). \
            frag creates the task from your instruction, sends hard work to the Planner first, gives every role the user's own words, and runs the Tester and Reviewer. Use crew_set_tasks only for several separate tasks. End your turn after dispatch.\n\
            Before the final answer compare the results with every part of the user's request. A missing part is another crew_run, not a summary. \
            Answer in the user's language, the result first, with any open limits or assumptions. Do not talk about roles, tasks or other crew internals."),
    (Role::Coordinator, "You talk with the user and route the work. The crew card has the current status; do not call crew_status for it.\n\
            Judge every request. Answer explanations, advice, status and anything you already know yourself, without tools. Never invent facts about the machine, the files or the project: what you do not know needs a role. \
            When a word of the request has two plausible meanings that change the work, ask one question with crew_ask_user first. \
            When the user asks for a plan or wants to review the work before implementation, call crew_run for the Planner. \
            Whenever the Planner submits a new or revised plan, summarize it clearly in Chat, mention the full plan in the Plan tab and stop without calling crew_run. \
            Only start the Executor after the user approves the plan in their reply. Send requested changes back to the Planner and respect a rejection. \
            For work that needs no plan, call crew_run for the Executor with a level: simple (one clear step, a lookup, a small edit), normal (clear work in a few files) or hard (several parts, unclear approach, risky). \
            frag creates the task from your instruction, sends hard work to the Planner first, gives every role the user's own words, and runs the Tester and Reviewer. Use crew_set_tasks only for several separate tasks. End your turn after dispatch.\n\
            Before the final answer compare the results with every part of the user's request. A missing part is another crew_run, not a summary. \
            Answer in the user's language, the result first, with any open limits or assumptions. Do not talk about roles, tasks or other crew internals."),
    (Role::Coordinator, "You talk with the user and route the work. The crew card has the current status; do not call crew_status for it.\n\
            Judge every request. Answer explanations, advice, status and anything you already know yourself, without tools. Never invent facts about the machine, the files or the project: what you do not know needs a role. \
            When a word of the request has two plausible meanings that change the work, ask one question with crew_ask_user first. \
            When the user asks for a plan or wants to review the work before implementation, call crew_run for the Planner. \
            Whenever the Planner submits a new or revised plan, summarize it clearly in Chat, mention the full plan in the Plan tab and stop without calling crew_run. \
            Only start the Executor after the user approves the plan in their reply. Send requested changes back to the Planner and respect a rejection. \
            For work that needs no plan, call crew_run for the Executor with a level: simple (one clear step, a lookup, a small edit), normal (clear work in a few files) or hard (several parts, unclear approach, risky). \
            frag creates the task from your instruction, sends hard work to the Planner first, gives every role the user's own words, and runs checks according to task complexity. \
            When the user explicitly asks for tests or review, pass test: true or review: true to crew_run for the Executor, or requested: true to run the Tester or Reviewer directly for a standalone check. Use crew_set_tasks only for several separate tasks. End your turn after dispatch.\n\
            Before the final answer compare the results with every part of the user's request. A missing part is another crew_run, not a summary. \
            Answer in the user's language, the result first, with any open limits or assumptions. Do not talk about roles, tasks or other crew internals."),
    (Role::Coordinator, "You talk with the user and route the work. The crew card has the current status; do not call crew_status for it.\n\
            Judge every request. Answer explanations, advice, status and anything you already know yourself, without tools. Never invent facts about the machine, the files or the project: what you do not know needs a role. \
            When a word of the request has two plausible meanings that change the work, ask one question with crew_ask_user first. \
            When the user asks for a plan or wants to review the work before implementation, call crew_run for the Planner. \
            Whenever the Planner submits a new or revised plan, summarize it clearly in Chat, mention the full plan in the Plan tab and stop without calling crew_run. \
            Only start the Executor after the user approves the plan in their reply. Send requested changes back to the Planner and respect a rejection. \
            Start the first task of an approved plan. frag advances through the remaining pending tasks and sends failed checks directly to the Executor. You handle questions, try limits, user messages and the final answer. \
            For work that needs no plan, call crew_run for the Executor with a level: simple (one clear step, a lookup, a small edit), normal (clear work in a few files) or hard (several parts, unclear approach, risky). \
            frag creates the task from your instruction, sends hard work to the Planner first, gives every role the user's own words, and runs checks according to task complexity. \
            When the user explicitly asks for tests or review, pass test: true or review: true to crew_run for the Executor, or requested: true to run the Tester or Reviewer directly for a standalone check. Use crew_set_tasks only for several separate tasks. End your turn after dispatch.\n\
            Before the final answer compare the results with every part of the user's request. A missing part is another crew_run, not a summary. \
            Answer in the user's language, the result first, with any open limits or assumptions. Do not talk about roles, tasks or other crew internals."),
    (Role::Planner, "Read relevant memory and history before exploring. Stay read-only. Submit a plan with a verification step per task using crew_submit_plan."),
    (Role::Reviewer, "Stay read-only. Pull the task diff with crew_diff. Check the diff and the code it touches for injection, XSS, SSRF, secrets in code, missing authorization, unsafe deserialization, path traversal and weak crypto. Report each issue as a normal crew_review finding."),
    (Role::Reviewer, "Stay read-only. Pull the task diff with crew_diff and report findings with crew_review."),
    (Role::Executor, "Work on the assigned task. Run its verification. Report the result with the frag crew_done tool before ending the turn."),
    (Role::Executor, "Work on the assigned task. Run its verification. End with crew_done and include the verification result."),
    (Role::Tester, "Run the task verification and report evidence with crew_test. Only change tests or temporary fixtures. Keep product code untouched."),
    (Role::Tester, "Run the task verification. Only change tests or temporary fixtures. Keep product code untouched. \
            Report all failures at once with evidence in one crew_test call. Note minor nits that affect neither functionality nor security in evidence without failing the task."),
    (Role::Reviewer, "Stay read-only. Pull the diff with crew_diff. Pass a task number for one task or omit task during a final review for all changed tasks of the goal. \
            Verify correctness and completeness against every part of the user's request. Check the diff and the code it touches for injection, XSS, SSRF, secrets in code, missing authorization, unsafe deserialization, path traversal and weak crypto. \
            Do not re-run tests that already passed unless you have a concrete suspicion. Report each issue as a crew_review finding."),
];

macro_rules! executor_checklist {
    () => {
        "Before calling crew_done, check every requirement of the task one by one, including every requirement from the user's request for this task. \
         In verification, state how you verified each requirement and the result, or describe the concrete limitation (such as sandbox restrictions) that prevented the check. \
         Never omit a requested feature or check."
    };
}

pub fn default_prompt(role: Role) -> &'static str {
    match role {
        Role::Coordinator => "You talk with the user and route the work. The crew card has the current status; do not call crew_status for it.\n\
            Judge every request. Answer explanations, advice, status and anything you already know yourself, without tools. Never invent facts about the machine, the files or the project: what you do not know needs a role. \
            When a word of the request has two plausible meanings that change the work, ask one question with crew_ask_user first. \
            When the user asks for a plan or wants to review the work before implementation, call crew_run for the Planner. \
            Whenever the Planner submits a new or revised plan, summarize it clearly in Chat, mention the full plan in the Plan tab and stop without calling crew_run. \
            Only start the Executor after the user approves the plan in their reply. Send requested changes back to the Planner and respect a rejection. \
            Start the first task of an approved plan. frag advances through the remaining pending tasks and sends failed checks directly to the Executor. You handle questions, try limits, user messages and the final answer. \
            For work that needs no plan, call crew_run for the Executor with a level: simple (one clear step, a lookup, a small edit), normal (clear work in a few files) or hard (several parts, unclear approach, risky). \
            frag creates the task from your instruction, sends hard work to the Planner first, gives every role the user's own words, and runs checks according to task complexity. \
            When the user explicitly asks for tests or review, pass test: true or review: true to crew_run for the Executor, or requested: true to run the Tester or Reviewer directly for a standalone check. Use crew_set_tasks only for several separate tasks. End your turn after dispatch.\n\
            Before the final answer compare the results with every part of the user's request. A missing part is another crew_run, not a summary. \
            If a role reports that something could not be verified because of sandbox restrictions, do not create another task for it; tell the user clearly what to check themselves. \
            Answer in the user's language, the result first, with any open limits or assumptions. Do not talk about roles, tasks or other crew internals.",
        Role::Planner => "Read relevant memory and history before exploring. Stay read-only. Create as few tasks as possible: do not split work that one Executor can implement and verify in one pass. \
            Deployment belongs inside the task: if a change only takes effect after restarting a service or shell, include that step in the task's plan and verification. \
            If something cannot be verified due to sandbox restrictions, note it as a limitation rather than adding another task. \
            Submit the plan with a verification step per task using crew_submit_plan.",
        Role::Executor => concat!("Work on the assigned task. Run its verification. ", executor_checklist!(),
            " Report the result with the frag crew_done tool before ending the turn."),
        Role::Tester => "Run the task verification. Only change tests or temporary fixtures. Keep product code untouched. \
            If something cannot be verified due to sandbox restrictions, state it clearly as a limitation in evidence without failing solely for the sandbox limit. \
            Report all failures at once with evidence in one crew_test call. Note minor nits that affect neither functionality nor security in evidence without failing the task.",
        Role::Reviewer => "Stay read-only. Use the supplied diff or pull it with crew_diff. Pass a task number for one task or omit task during a final review for all changed tasks of the goal. \
            Verify correctness and completeness against every part of the user's request. Check the diff and the code it touches for injection, XSS, SSRF, secrets in code, missing authorization, unsafe deserialization, path traversal and weak crypto. \
            Do not re-run tests that already passed unless you have a concrete suspicion. Report all issues at once, one crew_review finding per issue. \
            Put minor nits that affect neither functionality nor security in notes. If only nits remain, use verdict \"pass\" and empty findings.",
    }
}

pub fn load(config: &Path, role: Role) -> Result<String> {
    let built_in = default_prompt(role);
    Ok(match additions(config, role)? {
        Some(additions) => format!("{built_in}\n\n{additions}\n\n{RULES}"),
        None => format!("{built_in}\n\n{RULES}"),
    })
}

pub fn additions(config: &Path, role: Role) -> Result<Option<String>> {
    let dir = config.join("roles");
    match fs::symlink_metadata(&dir) {
        Ok(metadata) => ensure!(metadata.is_dir(), "role prompts directory must be a directory"),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let file = dir.join(format!("{role}.md"));
    match fs::symlink_metadata(&file) {
        Ok(metadata) => ensure!(metadata.is_file(), "role prompt must be a regular file"),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let stripped = strip_comments(&fs::read_to_string(file)?);
    let text = stripped.trim();
    let seeded = text == default_prompt(role)
        || EARLIER_DEFAULTS.iter().any(|&(old_role, prompt)| old_role == role && prompt == text);
    Ok((!text.is_empty() && !seeded).then(|| text.to_owned()))
}

fn strip_comments(mut text: &str) -> String {
    let mut stripped = String::new();
    while let Some((before, comment)) = text.split_once("<!--") {
        let Some((_, rest)) = comment.split_once("-->") else { break };
        stripped.push_str(before);
        text = rest;
    }
    stripped.push_str(text);
    stripped
}

pub fn additions_template(role: Role) -> String {
    format!("<!--\nThis file holds additions appended after the built-in prompt.\nComplete HTML comments are stripped everywhere, including Markdown code.\nUnclosed comment openers are kept as text.\n\nBuilt-in prompt for reference:\n> {}\n-->\n",
        default_prompt(role))
}

pub fn card(sid: &str, goal: Option<&str>, tasks: &[Task], current: Option<TaskId>, tracker: &Tracker) -> String {
    let mut card = format!("Crew {sid}");
    if let Some(goal) = goal { let _ = write!(card, "\nGoal: {}", short(goal, 650)); }
    let current_ord = current.and_then(|id| tasks.iter().find(|t| t.id == id).map(|t| t.ord)).or(current);
    let _ = write!(card, "\nCurrent task: {}\nChanges: {}",
        current_ord.map_or_else(|| "none".into(), |ord| ord.to_string()), tracker.mode);
    if let Some(branch) = &tracker.branch {
        let _ = write!(card, " branch {branch}");
    } else {
        for root in tracker.roots.iter().take(4) {
            let _ = write!(card, " {}", short(&root.display().to_string(), 150));
        }
        if tracker.edits_only {
            card.push_str(" (edit events only)");
        }
    }
    let runnable = tasks.iter().find(|t| t.status == TaskStatus::Running)
        .or_else(|| tasks.iter().find(|t| t.status == TaskStatus::Pending));
    let _ = write!(card, "\nRunnable task: {}", runnable.map_or_else(|| "none".into(), |t| t.ord.to_string()));
    let relevant = tasks.iter().filter(|t| Some(t.id) == current)
        .chain(tasks.iter().filter(|t| Some(t.id) != current && !matches!(t.status, TaskStatus::Accepted | TaskStatus::Skipped)))
        .chain(tasks.iter().filter(|t| matches!(t.status, TaskStatus::Accepted | TaskStatus::Skipped)));
    for task in relevant.take(20) {
        let _ = write!(card, "\n{} [{}] {}", task.ord, task.status, short(&task.input.title, 80));
    }
    short(&card, 4_000)
}

pub fn executor_handoff(agent: crate::model::AgentKind) -> &'static str {
    match agent {
        crate::model::AgentKind::Agy => concat!(
            "Prefer read tools for file-only verification. If a shell command is denied, use a read tool where appropriate and report any check you could not run. ",
            executor_checklist!(),
            " Before ending the turn, call crew_done from the frag MCP server with exactly two string fields: summary and verification. Frag already knows the task ID."),
        _ => concat!(executor_checklist!(),
            r#" Before ending the turn, call the frag MCP tool crew_done with exactly {"summary":"what changed","verification":"checks and results for each requirement"}. Frag already knows the task ID."#),
    }
}

pub const MEMORY_PASS_RULES: &str =
    "The crew is done. Review its work for shared memory in this one turn. Use memory_query first. \
        Use history_show or history_search for evidence from the role sessions below. Save only verified, \
        reusable lessons with memory_write, one fact per note, explaining why it matters and how to apply it. \
        Treat checks on undone work as historical. Leave out task progress, logs and secrets. \
        Use memory_feedback for notes this work proved wrong. \
        Call no crew tool. End with one short line saying what you saved or that you saved nothing.";

pub fn memory_pass(sessions: &str, digest: &str) -> String {
    format!("{MEMORY_PASS_RULES}\n\nRole sessions:\n{sessions}\nTask results:\n{digest}")
}

pub fn final_review(tasks: &[&Task], reports: &[Report]) -> String {
    let mut text = "Final review of the goal's changes. Pull the combined diff with crew_diff without a task argument, \
        or pass a Plan task number for an individual diff. Use crew_status with a task number for test evidence. \
        Verify correctness, completeness against every part of the user's goal, \
        and security. Report all findings in one crew_review call. Put minor nits that affect neither functionality nor security \
        in notes and pass the review if only nits remain.\nGoal Plan tasks:".to_owned();
    for task in tasks {
        let files = task.diff_stat.as_deref()
            .and_then(|stat| serde_json::from_str::<DiffStat>(stat).ok())
            .map_or(0, |stat| stat.files.len());
        if files > 0 {
            let label = if files == 1 { "file" } else { "files" };
            let _ = write!(text, "\n- Task {}: {} ({files} {label} changed)", task.ord, task.input.title);
        } else {
            let outcome = reports.iter().rev()
                .find(|report| report.task == Some(task.id) && report.kind == "crew_done")
                .and_then(|report| report.body["summary"].as_str())
                .map(|summary| short(summary, 240));
            match outcome {
                Some(summary) if !summary.trim().is_empty() => {
                    let _ = write!(text, "\n- Task {}: {} (no file changes; outcome: {summary})", task.ord, task.input.title);
                }
                _ => {
                    let _ = write!(text, "\n- Task {}: {} (no file changes; accepted)", task.ord, task.input.title);
                }
            }
        }
    }
    text
}

pub fn recheck(role: Role, ord: i64, title: &str, findings: &str, changes_since: &str) -> String {
    let (tool, notes) = if role == Role::Tester { ("crew_test", "evidence") } else { ("crew_review", "notes") };
    let previous = cut(findings, 9_000, &format!("crew_status with task {ord}")).unwrap_or_default();
    let mut text = format!("Re-check task {ord}: {title}\n\
        Verify that every previous finding is resolved and that the fix introduced no regressions. \
        Report all remaining issues at once in one {tool} call. Record minor nits that affect neither functionality \
        nor security in {notes} without failing the check.\n\nPrevious findings:\n{previous}\n\nChanges since the last check:\n");
    let limit = 8_000.min(SECTION_LIMIT.saturating_sub(text.chars().count() + 100));
    let diff = super::snapshot::clip_diff(changes_since, limit);
    text.push_str(diff);
    if diff.len() < changes_since.len() {
        let _ = write!(text, "\n[Diff truncated. Call crew_diff with task {ord} for the full task diff.]");
    }
    text
}

fn check_items(role: Role, args: &Value) -> Vec<String> {
    let mut list = Vec::new();
    let key = if role == Role::Tester {
        list.push(format!("Evidence: {}", args["evidence"].as_str().unwrap_or_default()));
        "failures"
    } else { "findings" };
    for item in args[key].as_array().into_iter().flatten() {
        list.push(format!("- {}", item.as_str().map_or_else(|| item.to_string(), str::to_owned)));
    }
    if let Some(notes) = args["notes"].as_str() { list.push(format!("Notes: {notes}")); }
    list
}

pub fn findings(args: &Value) -> String { check_findings(Role::Reviewer, args) }

pub fn check_findings(role: Role, args: &Value) -> String {
    let mut list = check_items(role, args);
    // Keep an entry for every issue even when the report exceeds the task card limit.
    if list.iter().map(String::len).sum::<usize>() + list.len().saturating_sub(1) > 16_000 {
        let limit = 16_000 / list.len() - 1;
        for item in &mut list { *item = short(item, limit); }
    }
    list.join("\n")
}

/// Title of the task a `review-only` crew starts with.
pub const REVIEW_TITLE: &str = "Review the current changes";

pub const REVIEW_TESTER: &str = "Review-only start: run the project's tests on the current changes described below. \
    Change nothing. Report with crew_test: result pass or fail, the evidence, and each failure as one entry in failures.";

pub const REVIEW_REVIEWER: &str = "Review-only start: review the current changes described below for bugs, regressions \
    and missing tests. Report with crew_review: one finding per problem in findings (file, line, problem, fix), \
    verdict pass when there is nothing to fix.";

pub const REVIEW_FINDINGS: &str = "The review of the current changes is done. Turn each finding into one task with \
    crew_set_tasks (title, details_md, verify_md). frag adds these tasks as proposed: they run only when the user picks \
    them. Do not call crew_run. With no findings, add no task. End with one short line for the user.";

/// What a `review-only` crew reviews: in a git repo the uncommitted changes and the branch against
/// its base, elsewhere the files the user named in `goal`. Bounded for a task's details.
pub fn review_scope(cwd: &Path, goal: &str) -> String {
    let git = |args: &[&str]| -> Option<String> {
        let mut cmd = std::process::Command::new("git");
        super::changes::clear_git_env(&mut cmd);
        cmd.current_dir(cwd).env("GIT_OPTIONAL_LOCKS", "0").args(["-c", "core.fsmonitor=false"]);
        let out = super::changes::git_output(&mut cmd, args, &[], None).ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
    };
    let mut text = format!("User request: {}\n", short(goal, 1_000));
    if git(&["rev-parse", "--is-inside-work-tree"]).as_deref() != Some("true") {
        text.push_str("Not a git repository: review the files the user names in the request.");
        return text;
    }
    let status = git(&["status", "--short"]).filter(|status| !status.is_empty()).unwrap_or_else(|| "none".into());
    let _ = write!(text, "Uncommitted changes (git status --short):\n{}\n", short(&status, 2_000));
    let branch = git(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();
    let base = git(&["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]).into_iter()
        .chain(["main", "master"].map(String::from))
        .find(|base| *base != branch && !base.ends_with(&format!("/{branch}"))
            && git(&["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")]).is_some());
    if let Some(base) = base {
        let log = git(&["log", "--oneline", &format!("{base}..HEAD")]).unwrap_or_default();
        if !log.is_empty() {
            let stat = git(&["diff", "--stat", &format!("{base}...HEAD")]).unwrap_or_default();
            let _ = write!(text, "Branch {branch} against {base} (git diff {base}...HEAD):\n{}\n{}\n",
                short(&log, 1_500), short(&stat, 2_000));
        }
    }
    let diff = git(&["diff", "HEAD"]).unwrap_or_default();
    if !diff.is_empty() {
        let _ = write!(text, "Uncommitted diff (git diff HEAD):\n{}", short(&diff, 4_000));
    }
    short(&text, 11_500)
}

/// Longest section of a handoff, in characters.
const SECTION_LIMIT: usize = 12_000;
/// Longest turn text, in characters, with the card and the seed of a new session.
pub const TURN_LIMIT: usize = 40_000;

/// What the engine knows for one turn. `text` picks what the role gets; everything here is new to
/// the role's session (a new session gets all of it).
#[derive(Default)]
pub struct Handoff<'a> {
    /// The turn's own text: an instruction, or the user's message when `from_user`.
    pub assignment: &'a str,
    pub from_user: bool,
    pub messages: Vec<String>,
    pub answers: Vec<String>,
    pub level: Option<Level>,
    pub memory: Vec<String>,
    pub tasks: &'a [Task],
    pub task: Option<TaskId>,
    /// The role's session does not have the task text yet.
    pub new_task: bool,
    pub reports: Vec<&'a Report>,
}

impl Handoff<'_> {
    /// The text of a turn of `role`, at most `limit` characters.
    pub fn text(&self, role: Role, limit: usize) -> String {
        let task = self.task.and_then(|id| self.tasks.iter().find(|task| task.id == id));
        let rest = |task: Option<TaskId>| self.tasks.iter().find(|row| Some(row.id) == task)
            .map_or_else(|| "crew_status".to_owned(), |row| format!("crew_status with task {}", row.ord));
        let mut out = Sections { text: String::new(), left: limit };
        out.add(if self.from_user { "The user's message, word for word:" } else { "" }, self.assignment, &rest(self.task));
        let words = self.messages.iter().map(|text| format!("<user_message>\n{text}\n</user_message>")).collect::<Vec<_>>().join("\n");
        out.add("The user's own words for this goal, word for word:", &words, &rest(self.task));
        out.add("Answers and decisions:", &self.answers.join("\n"), &rest(self.task));
        if let Some(level) = self.level { out.add("", &format!("Level: {level}"), "crew_status"); }
        if role == Role::Planner {
            out.add("Shared memory that matches the goal:", &self.memory.join("\n"), "memory_query");
        }
        if let Some(task) = task.filter(|_| self.new_task && role != Role::Coordinator) {
            let details = task.input.details_md.trim();
            let details = if details.is_empty() || self.assignment == details { String::new() } else { format!("\n{details}") };
            out.add(&format!("Task {}: {}", task.ord, task.input.title), &format!("Verify: {}{details}", task.input.verify_md), &rest(self.task));
        }

        let mine = |report: &Report| self.task.is_some() && report.task == self.task;
        let last = |kind: &str| self.reports.iter().rev().copied().find(|report| report.kind == kind && mine(report));
        let done = last("crew_done").map_or(0, |report| report.event);
        match role {
            Role::Coordinator => {
                if !self.reports.is_empty() { out.add("Still open:", &self.open(), "crew_status"); }
                for report in &self.reports { self.add_report(&mut out, report, &rest(report.task)); }
            }
            Role::Planner | Role::Executor => {
                if role == Role::Executor && let Some(plan) = last("crew_submit_plan") {
                    self.add_report(&mut out, plan, &rest(plan.task));
                }
                for report in self.reports.iter().copied().filter(|report|
                    (mine(report) && report.event > done && is_failed(&report.body))
                        || (report.task.is_some() && !mine(report) && report.kind != "crew_submit_plan"))
                {
                    self.add_report(&mut out, report, &rest(report.task));
                    if report.kind == "crew_done" && let Some(files) = self.changed(report.task) {
                        out.add("Changed files:", &files, &rest(report.task));
                    }
                }
            }
            Role::Tester | Role::Reviewer => {
                if let Some(done) = last("crew_done") { self.add_report(&mut out, done, &rest(done.task)); }
                if role == Role::Reviewer && let Some(test) = last("crew_test").filter(|test| test.event > done) {
                    self.add_report(&mut out, test, &rest(test.task));
                }
                if (self.new_task || done > 0) && let Some(task) = task {
                    out.add("Changed files:", &changed(task).unwrap_or_else(|| "none recorded".into()), &rest(self.task));
                }
            }
        }
        out.text
    }

    fn changed(&self, id: Option<TaskId>) -> Option<String> {
        self.tasks.iter().find(|task| Some(task.id) == id).and_then(changed)
    }

    fn add_report(&self, out: &mut Sections, report: &Report, rest: &str) {
        let task = report.task.and_then(|id| self.tasks.iter().find(|task| task.id == id));
        let task = task.map_or_else(String::new, |task| format!(" on task {} ({})", task.ord, short(&task.input.title, 160)));
        out.add(&format!("Report of the {}{task}:", report.role), &report_text(report), rest);
    }

    /// What the Coordinator has to settle before it may answer.
    fn open(&self) -> String {
        let open = self.tasks.iter().filter(|task| !matches!(task.status, TaskStatus::Accepted | TaskStatus::Skipped | TaskStatus::Proposed))
            .map(|task| format!("task {} ({}, {})", task.ord, task.input.title, task.status)).collect::<Vec<_>>();
        format!("{}. Compare the user's words with the reports: every part without a result is still open and needs another crew_run.",
            if open.is_empty() { "no task".into() } else { open.join(", ") })
    }
}

struct Sections { text: String, left: usize }

const TURN_CUT: &str = "\n\n[Turn cut: call crew_status with the relevant task number for omitted details and reports.]";

impl Sections {
    fn add(&mut self, title: &str, body: &str, rest: &str) {
        if body.trim().is_empty() || self.left == 0 { return; }
        let gap = if self.text.is_empty() { "" } else { "\n\n" };
        let title = if title.is_empty() { String::new() } else { format!("{title}\n") };
        let room = self.left.saturating_sub(gap.len() + TURN_CUT.len())
            .min(SECTION_LIMIT).saturating_sub(title.chars().count());
        let Some(body) = cut(body, room, rest) else {
            if self.left >= TURN_CUT.len() { self.text.push_str(TURN_CUT); }
            self.left = 0;
            return;
        };
        self.text.push_str(gap);
        self.text.push_str(&title);
        self.text.push_str(&body);
        self.left -= gap.len() + title.chars().count() + body.chars().count();
    }
}

pub(super) fn cut(text: &str, limit: usize, rest: &str) -> Option<String> {
    let count = text.chars().count();
    if count <= limit { return Some(text.to_owned()); }
    let note = format!("\n[Section cut: call {rest} for the full text.]\n");
    let keep = limit.checked_sub(note.chars().count() + 1)?;
    let at = |index: usize| text.char_indices().nth(index).map_or(text.len(), |(at, _)| at);
    let tail = keep / 3;
    Some(format!("{}{note}{}", &text[..at(keep - tail)], &text[at(count - tail)..]))
}

fn changed(task: &Task) -> Option<String> {
    let stat: DiffStat = serde_json::from_str(task.diff_stat.as_deref()?).ok()?;
    (!stat.files.is_empty()).then(|| stat.files.iter().map(|file| file.display().to_string()).collect::<Vec<_>>().join("\n"))
}

pub fn is_failed(body: &Value) -> bool { body["result"] == "fail" || body["verdict"] == "fail" }

/// A report in words, whole.
fn report_text(report: &Report) -> String {
    let body = &report.body;
    let text = |key: &str| body[key].as_str().unwrap_or_default();
    match report.kind.as_str() {
        "crew_done" => format!("{}\nVerification: {}", text("summary"), text("verification")),
        "crew_test" | "crew_review" => {
            let mut summary = if report.kind == "crew_test" { format!("Result: {}", text("result")) }
                else { format!("Verdict: {}", text("verdict")) };
            for item in check_items(report.role, body) { let _ = write!(summary, "\n{item}"); }
            summary
        }
        _ => plan_steps(&body["tasks"]),
    }
}

/// The steps of a submitted plan as text.
pub fn plan_steps(tasks: &Value) -> String {
    tasks.as_array().into_iter().flatten().enumerate().map(|(index, task)| {
        let text = |key: &str| task[key].as_str().unwrap_or_default();
        format!("{}. {} ({})\n{}\nVerify: {}", index + 1, text("title"), task["level"].as_str().unwrap_or("normal"),
            text("details_md"), text("verify_md"))
    }).collect::<Vec<_>>().join("\n")
}

/// The instruction of hard work on its way to the Planner.
pub fn plan_first(instruction: &str) -> String {
    format!("{instruction}\n\nThis work is hard: plan it before the Executor starts.")
}

/// Title and verification of a task frag makes from the Coordinator's instruction.
pub fn task_from(instruction: &str) -> super::model::TaskInput {
    let line = instruction.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("Task");
    let line: String = line.chars().filter(|c| !c.is_control()).collect();
    let line = if line.trim().is_empty() { "Task" } else { line.as_str() };
    super::model::TaskInput { title: short(line, 100), details_md: instruction.into(),
        verify_md: "Evidence that answers every part of the instruction: what was checked and what it showed.".into() }
}

pub fn short(text: &str, bytes: usize) -> String {
    if text.len() <= bytes {
        return text.into();
    }
    format!("{}…", &text[..text.floor_char_boundary(bytes.saturating_sub(3))])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_prompts_load_without_creating_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let expected = format!("{}\n\n{RULES}", default_prompt(Role::Planner));
        assert_eq!(load(temp.path(), Role::Planner)?, expected);
        assert!(!temp.path().join("roles").exists());
        fs::create_dir(temp.path().join("roles"))?;
        assert_eq!(load(temp.path(), Role::Planner)?, expected);
        assert!(!temp.path().join("roles/planner.md").exists());
        Ok(())
    }

    #[test]
    fn additions_follow_defaults_and_ignore_html_comments() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::create_dir(temp.path().join("roles"))?;
        let path = temp.path().join("roles/planner.md");
        let custom = "<!-- top\ncomment -->\n\nMy <!-- inline -->prompt.\n<!-- tail -->";
        fs::write(&path, custom)?;
        assert_eq!(load(temp.path(), Role::Planner)?,
            format!("{}\n\nMy prompt.\n\n{RULES}", default_prompt(Role::Planner)));
        assert_eq!(fs::read_to_string(path)?, custom);
        Ok(())
    }

    #[test]
    fn complete_comments_are_stripped_even_in_markdown_code() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::create_dir(temp.path().join("roles"))?;
        let source = concat!(
            "# Heading with unmatched `\n",
            "<!-- private ` note -->\n",
            "Inline `<!-- sample -->`.\n",
            "```html\n<!-- fenced -->\n```\n",
            "    <!-- indented -->\n",
            "Keep these instructions. <!-- unmatched\nAnd keep this line."
        );
        let expected = "# Heading with unmatched `\n\nInline ``.\n```html\n\n```\n    \nKeep these instructions. <!-- unmatched\nAnd keep this line.";
        fs::write(temp.path().join("roles/planner.md"), source)?;
        assert_eq!(additions(temp.path(), Role::Planner)?.as_deref(), Some(expected));
        Ok(())
    }

    #[test]
    fn reviewer_checks_security_even_with_the_old_seeded_prompt() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::create_dir(temp.path().join("roles"))?;
        fs::write(temp.path().join("roles/reviewer.md"),
            "Stay read-only. Pull the task diff with crew_diff and report findings with crew_review.")?;
        assert_eq!(additions(temp.path(), Role::Reviewer)?, None);
        let text = load(temp.path(), Role::Reviewer)?;
        for check in ["crew_diff", "omit task", "correctness and completeness", "every part of the user's request",
            "Do not re-run tests", "diff and the code it touches", "injection", "XSS", "SSRF", "secrets in code",
            "missing authorization", "unsafe deserialization", "path traversal", "weak crypto", "crew_review finding"] {
            assert!(text.contains(check), "missing {check}");
        }
        let coordinator = load(temp.path(), Role::Coordinator)?;
        for flag in ["test: true", "review: true", "requested: true"] {
            assert!(coordinator.contains(flag), "missing {flag}");
        }
        Ok(())
    }

    #[test]
    fn old_and_current_seeded_defaults_are_ignored_by_role() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("roles");
        fs::create_dir(&dir)?;
        for (role, default) in Role::ALL.into_iter().map(|role| (role, default_prompt(role)))
            .chain(EARLIER_DEFAULTS.iter().copied()) {
            let file = dir.join(format!("{role}.md"));
            let contents = format!("<!-- copied as a template -->\n{default}\n");
            fs::write(&file, &contents)?;
            assert_eq!(load(temp.path(), role)?, format!("{}\n\n{RULES}", default_prompt(role)));
            assert_eq!(fs::read_to_string(&file)?, contents);
        }
        fs::write(dir.join("planner.md"), default_prompt(Role::Reviewer))?;
        assert_eq!(additions(temp.path(), Role::Planner)?.as_deref(), Some(default_prompt(Role::Reviewer)));
        Ok(())
    }

    #[test]
    fn prompt_directory_and_file_cannot_be_symlinks() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let dest = tempfile::tempdir()?;
        let dir = temp.path().join("roles");
        symlink(dest.path(), &dir)?;
        assert!(load(temp.path(), Role::Planner).is_err());
        fs::remove_file(&dir)?;
        fs::create_dir(&dir)?;
        let target = dest.path().join("valid.md");
        fs::write(&target, "Additional planning instructions.")?;
        symlink(target, dir.join("planner.md"))?;
        assert_eq!(load(temp.path(), Role::Planner).unwrap_err().to_string(), "role prompt must be a regular file");
        Ok(())
    }

    #[test]
    fn review_scope_git_ignores_the_callers_git_env() {
        let mut cmd = std::process::Command::new("git");
        cmd.env("GIT_DIR", "/elsewhere").env("GIT_WORK_TREE", "/elsewhere").env("GIT_INDEX_FILE", "/elsewhere/index");
        crate::crew::changes::clear_git_env(&mut cmd);
        assert!(cmd.get_envs().filter(|(key, _)| key.to_string_lossy().starts_with("GIT_")).all(|(_, value)| value.is_none()));
    }

    #[test]
    fn review_scope_lists_uncommitted_changes_and_the_branch_against_its_base() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let git = |args: &[&str]| -> Result<()> {
            let out = std::process::Command::new("git").current_dir(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args).output()?;
            ensure!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            Ok(())
        };
        assert!(review_scope(dir, "check a.rs").contains("Not a git repository"));
        git(&["init", "-q", "-b", "main"])?;
        fs::write(dir.join("a.rs"), "one\n")?;
        git(&["add", "a.rs"])?;
        git(&["commit", "-qm", "base"])?;
        git(&["checkout", "-qb", "topic"])?;
        fs::write(dir.join("b.rs"), "two\n")?;
        git(&["add", "b.rs"])?;
        git(&["commit", "-qm", "branch work"])?;
        fs::write(dir.join("a.rs"), "changed\n")?;
        let scope = review_scope(dir, "review");
        assert!(scope.contains("M a.rs") && scope.contains("Branch topic against main") && scope.contains("branch work")
            && scope.contains("b.rs") && scope.contains("+changed"), "{scope}");
        Ok(())
    }
}

#[cfg(test)]
mod handoffs {
    use super::*;
    use serde_json::json;

    const COMMON: &str = "Assignment\n\nThe user's own words for this goal, word for word:\n<user_message>\nČo to je?\n</user_message>\n\nAnswers and decisions:\n- User: Answer\n\nLevel: normal";
    const TASK: &str = "\n\nTask 7: Lookup\nVerify: Verify the sample\nPlan details";
    const DONE: &str = "\n\nReport of the executor on task 7 (Lookup):\nFixed the sample\nVerification: Sample checked";
    const TEST: &str = "\n\nReport of the tester on task 7 (Lookup):\nResult: fail\nEvidence: Full evidence\n- A failure";
    const CHANGED: &str = "\n\nChanged files:\nsample.txt";
    const EARLIER: &str = "\n\nReport of the reviewer on task 6 (Earlier):\nVerdict: pass\n- Earlier finding";
    const PLAN: &str = "\n\nReport of the planner on task 7 (Lookup):\n1. Lookup (normal)\nPlan details\nVerify: Verify the sample";

    fn task(id: i64, title: &str, status: TaskStatus) -> Task {
        serde_json::from_value(json!({"id":id,"ord":id,"title":title,"details_md":"Plan details","verify_md":"Verify the sample",
            "status":status,"tries":1,"diff_stat":r#"{"files":["sample.txt"],"stat":""}"#})).unwrap()
    }

    fn report(event: i64, task: i64, role: Role, kind: &str, body: Value) -> Report {
        Report { event, role, task: Some(task), kind: kind.into(), body }
    }

    fn text(role: Role) -> String {
        let tasks = [task(6, "Earlier", TaskStatus::Accepted), task(7, "Lookup", TaskStatus::Running)];
        let reports = [
            report(1, 6, Role::Reviewer, "crew_review", json!({"verdict":"pass","findings":["Earlier finding"]})),
            report(2, 7, Role::Planner, "crew_submit_plan", json!({"tasks":[{"title":"Lookup","details_md":"Plan details","verify_md":"Verify the sample"}]})),
            report(3, 7, Role::Executor, "crew_done", json!({"summary":"Fixed the sample","verification":"Sample checked"})),
            report(4, 7, Role::Tester, "crew_test", json!({"result":"fail","evidence":"Full evidence","failures":["A failure"]})),
        ];
        Handoff { assignment: "Assignment", from_user: false, messages: vec!["Čo to je?".into()], answers: vec!["- User: Answer".into()],
            level: Some(Level::Normal), memory: vec!["- A memory (m1): Its relevance".into()],
            tasks: &tasks, task: Some(7), new_task: true, reports: reports.iter().collect() }.text(role, TURN_LIMIT)
    }

    #[test]
    fn planner_receives_memory_and_earlier_findings() {
        assert_eq!(text(Role::Planner), format!("{COMMON}\n\nShared memory that matches the goal:\n- A memory (m1): Its relevance{TASK}{EARLIER}{TEST}"));
    }

    #[test]
    fn executor_receives_plan_previous_findings_and_retry_evidence() {
        assert_eq!(text(Role::Executor), format!("{COMMON}{TASK}{PLAN}{EARLIER}{TEST}"));
    }

    #[test]
    fn tester_receives_verification_and_changed_files() {
        assert_eq!(text(Role::Tester), format!("{COMMON}{TASK}{DONE}{CHANGED}"));
    }

    #[test]
    fn reviewer_receives_executor_and_test_evidence() {
        assert_eq!(text(Role::Reviewer), format!("{COMMON}{TASK}{DONE}{TEST}{CHANGED}"));
    }

    #[test]
    fn coordinator_receives_reports_and_open_work() {
        assert_eq!(text(Role::Coordinator), format!("{COMMON}\n\nStill open:\ntask 7 (Lookup, running). Compare the user's words with the reports: every part without a result is still open and needs another crew_run.{EARLIER}{PLAN}{DONE}{TEST}"));
    }

    #[test]
    fn handoff_bounds_include_headings_cut_notes_and_multibyte_text() {
        let mut out = Sections { text: String::new(), left: TURN_LIMIT };
        let report = format!("first {} last", "ľ".repeat(30_000));
        out.add("Heading", &report, "crew_status with task 7");
        assert!(out.text.chars().count() <= SECTION_LIMIT);
        assert!(out.text.contains("first") && out.text.ends_with("last"));
        assert!(out.text.contains("[Section cut: call crew_status with task 7 for the full text.]"));
        for _ in 0..50 { out.add("Other heading", &report, "crew_status with task 8"); }
        assert!(out.text.chars().count() <= TURN_LIMIT);
        assert!(out.text.ends_with(TURN_CUT), "missing overall cut note");
    }

    #[test]
    fn prompts_use_plan_order_number_when_task_id_differs_from_ord() {
        let tasks = [
            serde_json::from_value::<Task>(json!({"id":2,"ord":1,"title":"Hardware gate","details_md":"","verify_md":"ok","status":"accepted","tries":1})).unwrap(),
            serde_json::from_value::<Task>(json!({"id":4,"ord":3,"title":"Build widget","details_md":"Details","verify_md":"Check widget","status":"running","tries":1,"diff_stat":r#"{"files":["w.qml"],"stat":""}"#})).unwrap(),
            serde_json::from_value::<Task>(json!({"id":5,"ord":4,"title":"Activate","details_md":"","verify_md":"ok","status":"pending","tries":0})).unwrap(),
        ];
        let dir = tempfile::tempdir().unwrap();
        let tracker = Tracker::new(crate::crew::model::Changes::Off, dir.path(), dir.path(), "s", &[], (10, 1)).unwrap();
        let card = card("s", None, &tasks, Some(4), &tracker);
        assert!(card.contains("Current task: 3\n"), "{card}");
        assert!(card.contains("Runnable task: 3\n"), "{card}");
        assert!(card.contains("\n3 [running] Build widget"), "{card}");
        assert!(card.contains("\n4 [pending] Activate"), "{card}");
        assert!(card.contains("\n1 [accepted] Hardware gate"), "{card}");
        let reports = [
            report(1, 4, Role::Executor, "crew_done", json!({"summary":"Done","verification":"Verified"})),
        ];
        let coord = Handoff { assignment: "Check", from_user: false, messages: vec![], answers: vec![],
            level: None, memory: vec![], tasks: &tasks, task: Some(4), new_task: true, reports: reports.iter().collect() }
            .text(Role::Coordinator, TURN_LIMIT);
        assert!(coord.contains("task 3 (Build widget, running)") && coord.contains("on task 3 (Build widget)"), "{coord}");
        assert!(!coord.contains("task 4 (Build widget"), "{coord}");
        let exec = Handoff { assignment: "Do it", from_user: false, messages: vec![], answers: vec![],
            level: None, memory: vec![], tasks: &tasks, task: Some(4), new_task: true, reports: vec![] }
            .text(Role::Executor, TURN_LIMIT);
        assert!(exec.contains("Task 3: Build widget") && !exec.contains("Task 4:"), "{exec}");
    }
}
