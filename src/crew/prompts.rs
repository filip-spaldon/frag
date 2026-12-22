//! What frag tells the roles of a crew: a short text when a role starts, and each job as its first message.
//! The agents know how to work; only what is special in a crew stands here.

use super::def::{Access, COORDINATOR, CrewDef, RoleDef, RunRule};
use super::flow::NewJob;
use super::report::{clip, flat};
use std::fmt::Write;

/// Characters of the Coordinator's prompt; the jobs of the roles are cut to fit.
const LEAD: usize = 1_600;
/// Characters of the user's message in a job.
const MESSAGE: usize = 2_000;

const ONCE: &str = "Write to the user once, at the end, in the language of the user's message. No progress messages.";
const SUBAGENTS: &str = "You may use your own subagents when it helps: independent searches, separate parts of a larger job, \
    a second look. Choose their model by difficulty. Not for small jobs. You answer for their result.";

/// The text a role starts with, from the definition of its crew.
pub fn prompt(crew: &CrewDef, name: &str, role: &RoleDef) -> String {
    if name == COORDINATOR { coordinator(crew, role) } else { member(name, role) }
}

fn coordinator(crew: &CrewDef, role: &RoleDef) -> String {
    let text = |job: usize| {
        let mut text = format!("You are the Coordinator of a crew of agents: the user writes to you.\n{ONCE}\n\n\
            Do small things yourself: a lookup, a command, an edit of a few lines. \
            Give larger work to a role with crew_run, then end your turn.\n");
        let others = || crew.roles.iter().filter(|(name, _)| *name != COORDINATOR);
        if others().next().is_none() {
            text.push_str("This crew has no other roles, so do all of it yourself.\n");
        }
        for (name, def) in others() {
            let star = if def.run == RunRule::AfterChanges { "*" } else { "" };
            let _ = writeln!(text, "- {name}{star} ({}, {}): {}", def.agent.name(), def.access.as_str(), clip(&flat(&def.job), job));
        }
        if others().any(|(_, def)| def.run == RunRule::AfterChanges) {
            text.push_str("Roles with * run by themselves after changes.\n");
        }
        text.push_str("\nA role sees the user's message and your instruction, not this conversation. Jobs run after your turn, one after \
            another, so write nothing yet: all results come to you in one message. Do not retell them: say what came out of it.\n\
            When the user writes while jobs wait, they go on only after crew_run or crew_continue.\n");
        if role.subagents {
            let _ = writeln!(text, "{SUBAGENTS}");
        }
        text + "Say plainly what was not done and why."
    };
    let mut job = LEAD;
    while job > 0 && text(job).chars().count() > LEAD {
        job -= 1;
    }
    text(job)
}

fn member(name: &str, role: &RoleDef) -> String {
    let access = match role.access {
        Access::Read => "You only read: change no files.",
        Access::Tests => "You run checks, and of the files you change only tests.",
        Access::Write => "You may change the project.",
    };
    let mut text = format!("You are the role {name} in a crew of agents. The Coordinator gives you jobs.\n{ONCE}\n\
        End every job with crew_report, in the same language. The Coordinator reads it and answers the user, \
        so your message is one sentence that does not repeat it.\n\
        If you cannot do something, report blocked and the reason. Never report done for work you did not do.\n{access}");
    if role.subagents {
        let _ = write!(text, "\n{SUBAGENTS}");
    }
    text
}

/// The message that starts a job. `message` is what the user wrote; a role gets nothing else of the
/// conversation. A job without an instruction checks the changes.
pub fn job_input(role: &RoleDef, message: &str, job: &NewJob) -> String {
    let mut text = format!("Your job in the crew: {}\n\nThe user's message:\n", role.job.trim());
    match message.char_indices().nth(MESSAGE) {
        Some((end, _)) => {
            let _ = writeln!(text, "{}\n(frag cut the message here, after 2,000 characters)", &message[..end]);
        }
        None => {
            let _ = writeln!(text, "{message}");
        }
    }
    if job.instruction.is_empty() {
        text.push_str("\nThe crew changed files, and crew_diff shows what. Do your job for these changes.\n");
    } else {
        let _ = writeln!(text, "\nWhat the Coordinator wants from you:\n{}", job.instruction.trim());
    }
    if !job.files.is_empty() {
        text.push_str("\nFiles:\n");
        for file in &job.files {
            let _ = writeln!(text, "- {}", flat(&file.to_string_lossy()));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crew::def::MAX_ROLES;
    use crate::model::AgentKind;

    const ALL: &str = "Write to the user once, at the end, in the language of the user's message. No progress messages.";
    const LEADS: [&str; 2] = [
        "Do small things yourself: a lookup, a command, an edit of a few lines. Give larger work to a role with crew_run, then end your turn.",
        "Say plainly what was not done and why.",
    ];
    const DELEGATES: &str = "You may use your own subagents when it helps: independent searches, separate parts of a larger job, a second look. Choose their model by difficulty. Not for small jobs. You answer for their result.";
    const HONEST: &str = "If you cannot do something, report blocked and the reason. Never report done for work you did not do.";

    fn role(access: Access, subagents: bool, job: &str) -> RoleDef {
        RoleDef { agent: AgentKind::Claude, model: String::new(), effort: String::new(), job: job.into(), access,
            run: if access == Access::Write { RunRule::OnRequest } else { RunRule::AfterChanges }, subagents, lean: None }
    }

    /// As many roles as a crew can have, with the longest names and long job texts.
    fn largest() -> CrewDef {
        let mut crew = CrewDef::built_in();
        crew.roles.retain(|name, _| name == COORDINATOR);
        for n in 1..MAX_ROLES {
            crew.roles.insert(format!("{}{n}", "r".repeat(23)), role(Access::Tests, true, &"Checks čo sa dá.\n".repeat(300)));
        }
        crew.validate().unwrap();
        crew
    }

    #[test]
    fn prompt_sizes_and_sentences() {
        for crew in [CrewDef::built_in(), largest()] {
            for (name, def) in &crew.roles {
                let text = prompt(&crew, name, def);
                let (most, sentences) = if name == COORDINATOR { (1_600, LEADS.to_vec()) } else { (900, vec![HONEST]) };
                assert!(text.chars().count() <= most, "{name}: {} characters", text.chars().count());
                for sentence in [ALL, DELEGATES].into_iter().chain(sentences) {
                    assert_eq!(text.matches(sentence).count(), 1, "{name}: {sentence}\n{text}");
                }
            }
        }
        let crew = CrewDef::built_in();
        for access in Access::ALL {
            for subagents in [true, false] {
                let name = "r".repeat(24);
                let text = prompt(&crew, &name, &role(access, subagents, &"Checks. ".repeat(300)));
                assert!(text.chars().count() <= 900 && text.contains(HONEST) && text.contains(ALL), "{text}");
                assert_eq!(text.contains("subagents"), subagents, "{text}");
            }
        }
    }

    #[test]
    fn prompt_lists_roles_with_their_jobs() {
        let crew = CrewDef::built_in();
        let text = prompt(&crew, COORDINATOR, &crew.roles[COORDINATOR]);
        for line in [
            "- executor (Codex, write): Implements a change and verifies it.",
            "- planner (Claude, read): Plans larger work: what to change, in which order, and what could go wrong.",
            "- reviewer* (Agy, read): Reviews the diff for bugs and security problems.",
            "- tester* (Claude, tests): Runs the checks for the change and reports what failed.",
        ] {
            assert!(text.lines().any(|l| l == line), "{line}\n{text}");
        }
        assert!(text.contains("Roles with * run by themselves after changes."), "{text}");
        assert!(!text.contains("- coordinator"), "{text}");
        // A cut job says so, and stays one line; every role is there.
        let crew = largest();
        let text = prompt(&crew, COORDINATOR, &crew.roles[COORDINATOR]);
        let listed: Vec<&str> = text.lines().filter(|l| l.starts_with("- r")).collect();
        assert!(listed.len() == MAX_ROLES - 1 && listed.iter().all(|l| l.contains(": Checks čo sa dá.") && l.ends_with('…')), "{text}");
        // A crew of the Coordinator alone.
        let mut crew = CrewDef::built_in();
        crew.roles.retain(|name, _| name == COORDINATOR);
        let text = prompt(&crew, COORDINATOR, &crew.roles[COORDINATOR]);
        assert!(text.contains("This crew has no other roles") && !text.contains("Roles with *"), "{text}");
        // The others learn neither the crew nor their job here: the job comes with each message.
        let crew = CrewDef::built_in();
        let text = prompt(&crew, "tester", &crew.roles["tester"]);
        assert!(!text.contains("executor") && !text.contains("Runs the checks"), "{text}");
    }

    #[test]
    fn job_input_has_no_history() {
        let tester = role(Access::Tests, true, "Runs the checks.");
        let first = NewJob { role: "tester".into(), instruction: "Run the parser tests.".into(), files: vec!["src/parser.rs".into()] };
        let second = NewJob { role: "tester".into(), instruction: "Run the CLI tests.\nOnly those.".into(),
            files: vec!["src/cli.rs".into(), "tests/cli tests.rs".into()] };
        job_input(&tester, "sprav parser", &first);
        assert_eq!(job_input(&tester, "a teraz\n  CLI, prosím", &second), "\
Your job in the crew: Runs the checks.

The user's message:
a teraz
  CLI, prosím

What the Coordinator wants from you:
Run the CLI tests.
Only those.

Files:
- src/cli.rs
- tests/cli tests.rs
");
        // Word for word up to the limit, and it says when there was more.
        let long = "ž".repeat(1_999) + "\nkoniec";
        let text = job_input(&tester, &long, &first);
        assert!(text.contains(&("ž".repeat(1_999) + "\n")) && !text.contains("koniec"), "{text}");
        assert!(text.contains("(frag cut the message here, after 2,000 characters)"), "{text}");
        assert!(!job_input(&tester, &"ž".repeat(2_000), &first).contains("cut"));
        // A role that runs after changes has no instruction.
        let check = NewJob { role: "tester".into(), instruction: String::new(), files: Vec::new() };
        let text = job_input(&tester, "sprav parser", &check);
        assert!(text.contains("crew_diff") && text.contains("sprav parser") && !text.contains("Files:"), "{text}");
        assert!(!text.contains("parser tests"), "{text}");
    }
}
