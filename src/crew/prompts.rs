use super::{changes::Tracker, model::{Role, Task, TaskId, TaskStatus}};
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
    (Role::Executor, "Work on the assigned task. Run its verification. End with crew_done and include the verification result."),
];

pub fn default_prompt(role: Role) -> &'static str {
    match role {
        Role::Coordinator => "The crew card already has the current status. Use it and role digests to route or answer immediately, without calling crew_status first. Answer explanation, advice, hypothetical and status-only requests directly without tools. Route concrete edits, repository lookups and test runs to the Executor with crew_run. Route explicit planning, cross-component changes and work with an unclear approach to the Planner first. If the card says there is no runnable task, use crew_set_tasks to add one with a verification step before dispatching the Executor. End your turn after dispatch. Route questions and report outcomes from role digests. The crew runs the Tester and Reviewer itself: after an accepted task with no runnable task left, report the outcome to the user without tools.",
        Role::Planner => "Read relevant memory and history before exploring. Stay read-only. Submit a plan with a verification step per task using crew_submit_plan.",
        Role::Executor => "Work on the assigned task. Run its verification. Report the result with the frag crew_done tool before ending the turn.",
        Role::Tester => "Run the task verification and report evidence with crew_test. Only change tests or temporary fixtures. Keep product code untouched.",
        Role::Reviewer => "Stay read-only. Pull the task diff with crew_diff and report findings with crew_review.",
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

pub fn card(sid: &str, goal: &str, tasks: &[Task], current: Option<TaskId>,
            tracker: &Tracker, decisions: &[String]) -> String {
    let mut card = format!("Crew {sid}\nGoal: {}\nCurrent task: {}\nChanges: {}",
        short(goal, 650), current.map_or_else(|| "none".into(), |id| id.to_string()), tracker.mode);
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
    let _ = write!(card, "\nRunnable task: {}", runnable.map_or_else(|| "none".into(), |t| t.id.to_string()));
    let relevant = tasks.iter().filter(|t| Some(t.id) == current)
        .chain(tasks.iter().filter(|t| Some(t.id) != current && !matches!(t.status, TaskStatus::Accepted | TaskStatus::Skipped)))
        .chain(tasks.iter().filter(|t| matches!(t.status, TaskStatus::Accepted | TaskStatus::Skipped)));
    for task in relevant.take(20) {
        let _ = write!(card, "\n{} [{}] {}", task.id, task.status, short(&task.input.title, 80));
    }
    for decision in decisions.iter().rev().take(4).rev() {
        let _ = write!(card, "\nDecision: {}", short(decision, 160));
    }
    short(&card, 4_000)
}

pub fn executor_handoff(agent: crate::model::AgentKind) -> &'static str {
    let done = r#"Before ending the turn, call the frag MCP tool crew_done with exactly {"summary":"what changed","verification":"what you checked and the result"}. Frag already knows the task ID. If verification is blocked, report the limitation in verification."#;
    match agent {
        crate::model::AgentKind::Agy => concat!(
            "Prefer read tools for file-only verification. If a shell command is denied, use a read tool where appropriate and report any check you could not run. ",
            r#"Before ending the turn, call crew_done from the frag MCP server with exactly two string fields: summary and verification. Frag already knows the task ID."#),
        _ => done,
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

pub fn digest(role: Role, text: &str) -> String {
    format!("{role}: {}", short(text, 700))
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
        assert!(digest(Role::Planner, &"é".repeat(900)).len() < 720);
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
}
