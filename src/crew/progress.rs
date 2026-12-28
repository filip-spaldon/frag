//! How the work of a crew goes and how it went: the steps its agents plan and what came of its jobs. All of it is from
//! events frag has anyway. No model is asked.

use crate::model::AgentKind;
use super::{JobId, Tokens};
use super::db::{Event, JobState, Kind};
use super::def::COORDINATOR;
use super::doing::command;
use super::driver::{PlanStep, StepState};
use super::policy;
use super::record::RefMove;
use super::view::{Turn, View};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub struct Step {
    pub text: String,
    pub state: StepState,
    /// How long it took, or takes until now, if the agent said when it began. None for less than a second.
    pub ms: Option<i64>,
}

/// The plan an agent made last, in its own words. Empty without one.
#[derive(Default)]
pub struct Plan(pub Vec<Step>);

impl Plan {
    /// `events`: those of one job, oldest first. `now`: none when nobody works on it any more.
    fn read<'a>(events: impl Iterator<Item = &'a Event>, now: Option<i64>) -> Self {
        let mut plan: Vec<(PlanStep, Option<i64>, Option<i64>)> = Vec::new();
        for event in events.filter(|event| event.kind == Kind::Plan) {
            let steps: Vec<PlanStep> = serde_json::from_value(event.payload["steps"].clone()).unwrap_or_default();
            let mut before = std::mem::take(&mut plan);
            plan = steps.into_iter().map(|step| {
                let known = before.iter().position(|(old, ..)| old.text == step.text).map(|at| before.remove(at));
                let (began, ended) = known.map_or((None, None), |(_, began, ended)| (began, ended));
                let times = match step.state {
                    StepState::Todo => (None, None),
                    StepState::Doing => (began.or(Some(event.at)), None),
                    StepState::Done => (began, ended.or(Some(event.at))),
                };
                (step, times.0, times.1)
            }).collect();
        }
        Self(plan.into_iter().map(|(step, began, ended)| Step { text: step.text, state: step.state, ms: ended.or(now).zip(began).map(|(end, began)| end - began).filter(|ms| *ms >= 1000) }).collect())
    }

    pub fn done(&self) -> usize { self.0.iter().filter(|step| step.state == StepState::Done).count() }

    /// The step it is at, or the one that comes next.
    pub fn present(&self) -> Option<&Step> {
        let find = |state| self.0.iter().find(|step| step.state == state);
        find(StepState::Doing).or_else(|| find(StepState::Todo))
    }
}

/// How a turn that is over went.
#[derive(Default)]
pub struct Story {
    /// From its start to the answer, or to its end without one. None for less than a second.
    pub took: Option<i64>,
    pub jobs: usize,
    /// What the Coordinator ran itself.
    pub commands: usize,
    /// Of all that worked on it.
    pub tokens: Tokens,
    /// Whether the tests passed. One that failed does until the same command, or one with fewer last words, passes. None without tests.
    pub passed: Option<bool>,
    pub parts: Vec<Part>,
}

/// What a job did, or the Coordinator itself.
pub struct Part {
    pub job: Option<JobId>,
    pub at: i64,
    pub role: String,
    /// The agent of Solo that did it, when more than one worked on the turn.
    pub agent: Option<AgentKind>,
    /// The first line of what it was told, or the steps it planned. Of the Coordinator, how much it ran or gave.
    pub what: String,
    /// In the folder of the crew.
    pub files: Vec<String>,
    /// The commands that ran tests, each with its last exit.
    pub tests: Vec<(String, i64)>,
    /// Of the turns of the Coordinator. A job has its own time.
    pub took: i64,
    pub tokens: Tokens,
}

/// A file that a role changed, with the lines added and removed once frag has counted them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub name: String,
    /// Where it is, as the name alone does not say for a file outside the crew's folder.
    pub path: PathBuf,
    pub lines: Option<(u64, u64)>,
    /// Whether it was new at first, and whether it is gone in the end.
    fate: (bool, bool),
}

/// What one role did for a message, in all its jobs.
pub struct Work {
    pub role: String,
    /// Whose work it is, if another agent did a part of it in the same place. Only in Solo.
    pub agent: Option<crate::model::AgentKind>,
    /// None of the Coordinator.
    pub jobs: Vec<JobId>,
    pub files: Vec<Edit>,
    /// The commands that ran tests, each with its last exit.
    pub tests: Vec<(String, i64)>,
    /// What became of the branches, in words.
    pub branches: Vec<String>,
    pub subagents: Vec<super::subagents::Subagent>,
}

/// All lines added and removed. None before any is counted.
pub fn lines<'a>(files: impl Iterator<Item = &'a Edit>) -> Option<(u64, u64)> {
    files.filter_map(|file| file.lines).reduce(|all, more| (all.0 + more.0, all.1 + more.1))
}

/// Whether a text a role wrote on its way tells the user something, and is not a word of its program.
fn is_note(text: &str) -> bool { text.chars().any(char::is_alphanumeric) && !text.trim_start().starts_with("[ede_diagnostic]") }

/// The branches that a role moved, made or removed. Another of the same name goes on from the first.
fn branches<'a>(events: impl Iterator<Item = &'a Event>) -> Vec<String> {
    let mut all: Vec<RefMove> = Vec::new();
    for moved in events.filter(|event| event.kind == Kind::Changes).flat_map(|event| serde_json::from_value::<Vec<RefMove>>(event.payload["refs"].clone()).unwrap_or_default()) {
        if !moved.name.starts_with("refs/heads/") { continue; }
        match all.iter_mut().find(|known| known.name == moved.name) {
            Some(known) => { known.commits = known.commits.zip(moved.commits).map(|(some, more)| some + more); known.to = moved.to; }
            None => all.push(moved),
        }
    }
    all.into_iter().filter_map(|moved| {
        let name = moved.name.trim_start_matches("refs/heads/");
        Some(match (&moved.from, &moved.to, moved.commits) {
            (None, None, _) => return None,
            (None, Some(_), _) => format!("new branch {name}"),
            (Some(_), None, _) => format!("removed branch {name}"),
            (_, _, Some(1)) => format!("1 commit on {name}"),
            (_, _, Some(commits @ 2..)) => format!("{commits} commits on {name}"),
            _ => format!("moved {name}"),
        })
    }).collect()
}

impl View {
    /// What the roles wrote on their way to an answer, oldest first.
    pub fn notes<'a>(&self, turn: &'a Turn) -> Vec<&'a Event> {
        let answer = turn.answer().map(|event| event.text.trim());
        turn.events.iter().filter(|event| event.kind == Kind::Said && is_note(&event.text) && Some(event.text.trim()) != answer).collect()
    }

    /// All files changed for a message, each once, whoever changed it.
    pub fn edited(&self, turn: &Turn) -> Vec<Edit> { self.edits(turn.events.iter(), false) }

    /// What each role did for a message, in the order they began. Until it is `over` the files that edit tools named count too.
    pub fn work(&self, turn: &Turn, over: bool) -> Vec<Work> {
        // In Solo the agent is the name, and it can change within a message.
        let begun = turn.events.iter().filter(|event| self.solo_in(Some(turn)) && event.kind == Kind::Turn && event.role.as_deref() == Some(COORDINATOR));
        let agents: HashMap<i64, crate::model::AgentKind> = begun.filter_map(|event| Some((event.id, crate::model::AgentKind::parse(event.payload["agent"].as_str()?)?))).collect();
        let last = agents.iter().max_by_key(|(id, _)| **id).map(|(_, agent)| *agent);
        let agent_of = |event: &Event| if event.role.as_deref() != Some(COORDINATOR) { None } else {
            agents.get(&event.id).or_else(|| agents.get(&event.parent?)).copied().or(last)
        };
        let mut roles: Vec<(&str, Option<crate::model::AgentKind>)> = Vec::new();
        for (role, event) in turn.events.iter().filter_map(|event| Some((event.role.as_deref().filter(|role| event.job.is_some() || *role == COORDINATOR)?, event))) {
            let one = (role, agent_of(event));
            if !roles.contains(&one) { roles.push(one); }
        }
        roles.into_iter().map(|(role, agent)| {
            let own = || turn.events.iter().filter(|event| event.role.as_deref() == Some(role) && agent_of(event) == agent);
            let jobs = turn.jobs.iter().copied().filter(|job| self.jobs.get(job).is_some_and(|job| job.job.role == role)).collect();
            Work { role: role.into(), agent, jobs, files: self.edits(own(), !over), tests: self.tests_of(own()), branches: branches(own()), subagents: self.subagents(own(), crate::model::now_ms()) }
        }).collect()
    }

    /// The files of these events, each once, without those that came and went. `named`: also those an edit tool named and nobody has counted.
    fn edits<'a>(&self, events: impl Iterator<Item = &'a Event>, named: bool) -> Vec<Edit> {
        let short = |path: &Path| path.strip_prefix(&self.cwd).ok().or(path.file_name().map(Path::new)).unwrap_or(path).to_string_lossy().into_owned();
        let mut files: Vec<Edit> = Vec::new();
        let mut known: HashMap<PathBuf, usize> = HashMap::new();
        let mut add = |path: &Path, lines: Option<(u64, u64)>, status: &str| match known.get(&Path::new(&self.cwd).join(path)).map(|at| &mut files[*at]) {
            Some(file) => {
                // A tool named it before it was counted.
                if file.lines.is_none() { file.fate.0 = status == "A"; }
                if lines.is_some() { file.fate.1 = status == "D"; }
                file.lines = match (file.lines, lines) { (Some(old), Some(new)) => Some((old.0 + new.0, old.1 + new.1)), (old, new) => new.or(old) };
            }
            None => {
                let full = Path::new(&self.cwd).join(path);
                known.insert(full.clone(), files.len());
                files.push(Edit { name: short(path), path: full, lines, fate: (status == "A", status == "D") });
            }
        };
        for event in events {
            if named && event.kind == Kind::File { add(Path::new(&event.text), None, ""); }
            if event.kind != Kind::Changes { continue; }
            for file in event.payload["files"].as_array().into_iter().flatten().filter(|file| file["named"] != false) {
                let Some(path) = file["path"].as_str() else { continue };
                add(Path::new(path), file["added"].as_u64().zip(file["removed"].as_u64()), file["status"].as_str().unwrap_or_default());
            }
        }
        files.retain(|file| file.fate != (true, true));
        files
    }

    /// The commands of these events that ran tests, each with its last exit.
    fn tests_of<'a>(&self, events: impl Iterator<Item = &'a Event>) -> Vec<(String, i64)> {
        let mut tests = Vec::new();
        for event in events.filter(|event| self.tests.contains(&event.id)) {
            let line = command(event.text.trim()).split_whitespace().collect::<Vec<_>>().join(" ");
            let cwd = event.payload["cwd"].as_str();
            tests.retain(|(folder, known, _)| *folder != cwd || *known != &event.text);
            if let Some(exit) = event.payload["exit"].as_i64() { tests.push((cwd, &event.text, (line, exit))); }
        }
        tests.into_iter().map(|(_, _, run)| run).collect()
    }

    /// The plan of a job as its agent has it now.
    pub fn plan(&self, job: JobId, now: i64) -> Plan {
        let now = self.jobs.get(&job).is_some_and(|job| job.job.state == JobState::Runs).then_some(now);
        self.turns.iter().find(|turn| turn.jobs.contains(&job))
            .map_or_else(Plan::default, |turn| Plan::read(turn.events.iter().filter(|event| event.job == Some(job)), now))
    }

    /// How a turn went. None while it is not over, and for an answer without any work behind it.
    pub fn story(&self, at: usize) -> Option<Story> {
        let turn = self.turns.get(at).filter(|turn| self.is_over(at, turn))?;
        let worked = |event: &Event| matches!(event.kind, Kind::Command | Kind::Changes | Kind::Refused | Kind::Error);
        let unanswered = turn.answer().is_none() && !turn.messages.is_empty() && turn.messages.iter().all(|message| !message.dropped);
        if turn.jobs.is_empty() && !unanswered && !turn.events.iter().any(worked) { return None; }
        let start = turn.events.iter().find(|event| event.kind == Kind::Turn);
        let end = turn.answer().or_else(|| turn.events.iter().rfind(|event| event.kind == Kind::TurnEnd));
        let own = self.own_agents(turn).into_iter().filter_map(|agent| self.own_part(turn, agent));
        let mut parts: Vec<Part> = own.chain(turn.jobs.iter().filter_map(|job| self.part(turn, *job))).collect();
        parts.sort_by_key(|part| part.at);
        let runs = turn.events.iter().filter(|event| self.tests.contains(&event.id));
        let passed = passed(runs.filter_map(|event| Some((event.payload["cwd"].as_str(), event.text.as_str(),
            event.payload["exit"].as_i64()?, event.payload["sandbox_refused"] == true))));
        Some(Story {
            took: start.zip(end).map(|(start, end)| end.at - start.at).filter(|ms| *ms >= 1000),
            jobs: turn.jobs.len(),
            commands: turn.events.iter().filter(|event| event.kind == Kind::Command && event.job.is_none()).count(),
            tokens: self.used(turn).into_iter().fold(Tokens::default(), |mut all, (_, tokens)| { all += tokens; all }),
            passed,
            parts,
        })
    }

    /// The agents of Solo that shared a turn, in the order they began. Else one without a name: whoever it was.
    fn own_agents(&self, turn: &Turn) -> Vec<Option<AgentKind>> {
        let mut agents = Vec::new();
        for event in turn.events.iter().filter(|event| self.solo_in(Some(turn)) && event.kind == Kind::Turn && self.is_own(turn, event, None)) {
            let agent = self.agent_at(Some(turn), event);
            if agent.is_some() && !agents.contains(&agent) { agents.push(agent); }
        }
        if agents.len() < 2 { vec![None] } else { agents }
    }

    /// Whether the Coordinator did it itself, and if one is named, with this agent.
    fn is_own(&self, turn: &Turn, event: &Event, agent: Option<AgentKind>) -> bool {
        event.job.is_none() && event.role.as_deref() == Some(COORDINATOR) && (agent.is_none() || self.agent_at(Some(turn), event) == agent)
    }

    /// The time and the tokens of the Coordinator's own turns that have ended, as its agent counts them then.
    pub fn own_use(&self, turn: &Turn, agent: Option<AgentKind>) -> (i64, Tokens) {
        let own = |event: &&Event| self.is_own(turn, event, agent);
        let mut all = (0, Tokens::default());
        for end in turn.events.iter().filter(own).filter(|event| event.kind == Kind::TurnEnd) {
            if let Some(start) = turn.events.iter().find(|event| Some(event.id) == end.parent) { all.0 += end.at - start.at; }
            all.1 += serde_json::from_value(end.payload["tokens"].clone()).unwrap_or_default();
        }
        all
    }

    /// The tokens of each that worked on a turn, under its name for the user, in the order they began.
    pub fn used(&self, turn: &Turn) -> Vec<(String, Tokens)> {
        let own = self.own_agents(turn).into_iter().map(|agent| (agent.map_or_else(|| self.title_in(Some(turn), COORDINATOR), |agent| agent.name().into()), self.own_use(turn, agent).1));
        let jobs = turn.jobs.iter().filter_map(|id| self.jobs.get(id)).map(|job| (self.title_in(Some(turn), &job.job.role), job.job.seen.tokens));
        let mut all: Vec<(String, Tokens)> = Vec::new();
        for (name, tokens) in own.chain(jobs) {
            match all.iter_mut().find(|(known, _)| *known == name) { Some((_, sum)) => *sum += tokens, None => all.push((name, tokens)) }
        }
        all.retain(|(_, tokens)| *tokens != Tokens::default());
        all
    }

    fn own_part(&self, turn: &Turn, agent: Option<AgentKind>) -> Option<Part> {
        let own = || turn.events.iter().filter(|event| self.is_own(turn, event, agent));
        let files: Vec<String> = self.edits(own(), false).into_iter().map(|file| file.name).collect();
        let tests = self.tests_of(own());
        let at = own().find(|event| event.kind == Kind::Turn)?.at;
        // A job comes from the turn before it.
        let gave = |job: &&Event| turn.events.iter().rfind(|event| event.id < job.id && event.kind == Kind::Turn && self.is_own(turn, event, None))
            .is_some_and(|start| self.is_own(turn, start, agent));
        let jobs = match agent {
            None => turn.jobs.len(),
            Some(_) => turn.events.iter().filter(|event| event.kind == Kind::Job).filter(gave).count(),
        };
        let what = match (own().filter(|event| event.kind == Kind::Command).count(), jobs) {
            (0, 0) => String::new(),
            (0, 1) => "gave 1 job".into(),
            (0, jobs) => format!("gave {jobs} jobs"),
            (1, _) => "1 command".into(),
            (commands, _) => format!("{commands} commands"),
        };
        let (took, tokens) = self.own_use(turn, agent);
        Some(Part { job: None, at, role: COORDINATOR.into(), agent, what, files, tests, took, tokens })
    }

    fn part(&self, turn: &Turn, id: JobId) -> Option<Part> {
        let job = Some(id);
        let own = || turn.events.iter().filter(|event| event.job == job);
        let files: Vec<String> = self.edits(own(), false).into_iter().map(|file| file.name).collect();
        let tests = self.tests_of(own());
        let told = own().find(|event| event.kind == Kind::Job)?;
        let at = own().find(|event| event.kind == Kind::Turn).unwrap_or(told).at;
        let mut what = told.text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default().trim_end_matches(['.', ':']).to_owned();
        if what.is_empty() { what = self.plan(id, 0).0.into_iter().map(|step| step.text).collect::<Vec<_>>().join(", "); }
        if what.is_empty() && files.is_empty() && tests.is_empty() { what = "check the changes".into(); }
        let (took, tokens) = (0, self.jobs.get(&id).map(|job| job.job.seen.tokens).unwrap_or_default());
        Some(Part { job, at, role: told.role.clone().unwrap_or_default(), agent: None, what, files, tests, took, tokens })
    }
}

/// What these are given are names of files and texts, also `test`.
const FILES: [&str; 14] = ["git", "cd", "rm", "mv", "cp", "ln", "touch", "mkdir", "rmdir", "chmod", "chown", "tar", "rsync", "echo"];

/// The part of a command that runs tests, by its own words: `cargo test`, `npm run test:unit`, `node --test`,
/// `python -m pytest`. Not one that only reads or edits something with such a name.
fn test_part(line: &str) -> Option<&str> {
    line.split(['\n', ';', '|', '&']).find(|part| {
        let mut words = part.split_whitespace().skip_while(|word| word.split_once('=').is_some_and(|(name, _)| name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')));
        let Some(program) = words.next().map(|word| word.rsplit('/').next().unwrap_or(word)) else { return false };
        let words: Vec<&str> = words.collect();
        // The builtin `test` compares, and git only names what it is about.
        let named = |word: &str| word.split([':', '-']).next() == Some("test") || word.ends_with("test") && !word.contains(['/', '.', '=']);
        !FILES.contains(&program) && (program != "test" && named(program) || words.contains(&"--test")
            || words.iter().filter(|word| !word.starts_with(['-', '+'])).take(2).any(|word| named(word)))
    })
}

/// Whether all tests pass after these commands, each with its exit.
fn passed<'a>(runs: impl Iterator<Item = (Option<&'a str>, &'a str, i64, bool)>) -> Option<bool> {
    let mut ran = false;
    let mut failed: Vec<(Option<&str>, &str, bool)> = Vec::new();
    for (cwd, line, exit, refused) in runs {
        if test_part(command(line.trim())).is_none() { continue; }
        ran = true;
        failed.retain(|&(folder, earlier, denied)| {
            folder != cwd || (line != earlier && (exit != 0 || super::report::settles_failure(line, earlier, denied).is_none()))
        });
        if exit != 0 { failed.push((cwd, line, refused)); }
    }
    ran.then_some(failed.is_empty())
}

/// Whether a command runs tests.
pub(super) fn runs_tests(line: &str, cwd: &Path) -> bool {
    let line = command(line.trim());
    // Most commands are out by their words, before the policy looks at the files they name.
    test_part(line).is_some() && {
        let request = policy::Request { kind: policy::Kind::Command(line), cwd, project: cwd, closed: &[] };
        !matches!(policy::classify(&request), policy::Class::Read | policy::Class::EditInside)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn event(id: i64, at: i64, kind: Kind, payload: Value) -> Event {
        Event { id, at, kind, role: Some("executor".into()), job: Some(1), parent: None, text: String::new(), payload }
    }

    #[test]
    fn a_plan_knows_its_present_step_and_how_long_the_others_took() {
        let steps = |states: [&str; 3]| {
            let steps: Vec<Value> = ["server", "page", "phone"].iter().zip(states).map(|(text, state)| json!({"text": text, "state": state})).collect();
            json!({"steps": steps})
        };
        let mut events = vec![event(1, 0, Kind::Plan, steps(["doing", "todo", "todo"])), event(2, 90_000, Kind::Said, json!({})),
            event(3, 100_000, Kind::Plan, steps(["done", "doing", "todo"]))];
        let times = |plan: &Plan| plan.0.iter().map(|step| step.ms).collect::<Vec<_>>();
        let plan = Plan::read(events.iter(), Some(400_000));
        assert_eq!((plan.done(), plan.present().unwrap().text.as_str(), times(&plan)), (1, "page", vec![Some(100_000), Some(300_000), None]));
        // It gave up in the middle: nobody knows how long it took.
        assert_eq!(times(&Plan::read(events.iter(), None)), [Some(100_000), None, None]);
        events.push(event(4, 500_000, Kind::Plan, steps(["done", "done", "done"])));
        let plan = Plan::read(events.iter(), None);
        // The last one never began by its agent's word.
        assert!(plan.done() == 3 && plan.present().is_none() && times(&plan) == [Some(100_000), Some(400_000), None]);
        events.push(event(5, 600_000, Kind::Plan, json!({"steps": []})));
        assert!(Plan::read(events.iter(), None).0.is_empty());
    }

    #[test]
    fn tests_pass_once_none_is_left_that_failed() {
        let success = (Some("/a"), "cargo test", 0, false);
        assert_eq!(passed([(Some("/b"), "cargo test", 1, false), success].into_iter()), Some(false));
        assert_eq!(passed([(Some("/a"), "cargo test one", 1, true), success].into_iter()), Some(false));
        let passed = |runs: &[(&'static str, i64)]| passed(runs.iter().map(|&(line, exit)| (None, line, exit, false)));
        assert_eq!(passed(&[("ls", 0)]), None);
        assert_eq!(passed(&[("cargo test --workspace", 1), ("cargo test", 0)]), Some(false));
        assert_eq!(passed(&[("cd app && node --test 2>&1", 1), ("node --test", 0)]), Some(false));
        assert_eq!(passed(&[("cargo test one", 101), ("cargo test", 0)]), Some(true));
        assert_eq!(passed(&[("cargo test -p a", 101), ("cargo test -p b", 0)]), Some(false));
        assert_eq!(passed(&[("npm run test:unit", 1), ("npm run test:e2e", 0)]), Some(false));
    }

    #[test]
    fn a_command_that_runs_tests_is_known_by_its_words() {
        let home = tempfile::tempdir().unwrap();
        for line in ["cargo test --offline", "cargo +nightly test", "npm test", "npm run test:unit", "node --test", "pytest -q", "python3 -m pytest tests", "npx vitest run",
            "/usr/bin/bash -lc 'cd app && go test ./...'", "RUST_BACKTRACE=1 cargo test", "make test", "./run-test"] {
            assert!(runs_tests(line, home.path()), "{line}");
        }
        for line in ["cargo build", "mkdir test", "ls test", "cd test", "rm -r test", "cat test", "grep test a.txt", "git commit -m test", "git add test", "test -f x", "echo latest", "node server.js", ""] {
            assert!(!runs_tests(line, home.path()), "{line}");
        }
    }
}
