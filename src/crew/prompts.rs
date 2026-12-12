use super::{changes::Tracker, model::{Role, Task, TaskId, TaskStatus}};
use anyhow::{Result, ensure};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::Path;

const RULES: &str = "Work on ordinary local software development only. Use only your assigned role and tools. Keep all handoffs in the crew tools. Ask about unclear scope, deletion, outside files or public actions. Permission settings never widen role access. Never push. Commit only when explicitly requested or in crew git mode.";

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
    let dir = config.join("roles");
    fs::create_dir_all(&dir)?;
    ensure!(fs::symlink_metadata(&dir)?.is_dir(), "role prompts directory must be a directory");
    let file = dir.join(format!("{role}.md"));
    match crate::adapters::create_private(&file) {
        Ok(mut output) => writeln!(output, "{}", default_prompt(role))?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    ensure!(fs::symlink_metadata(&file)?.is_file(), "role prompt must be a regular file");
    let text = fs::read_to_string(file)?;
    Ok(format!("{}\n\n{}", text.trim(), RULES))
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
    fn seeds_prompts_once_and_bounds_digest() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let initial = load(temp.path(), Role::Planner)?;
        assert!(initial.contains("Stay read-only"));
        let path = temp.path().join("roles/planner.md");
        fs::write(&path, "My prompt")?;
        assert!(load(temp.path(), Role::Planner)?.starts_with("My prompt"));
        assert_eq!(fs::read_to_string(path)?, "My prompt");
        assert!(digest(Role::Planner, &"é".repeat(900)).len() < 720);
        Ok(())
    }
}
