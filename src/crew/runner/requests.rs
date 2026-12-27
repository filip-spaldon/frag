//! What the agents may do: the policy first, then the user, and the recorder before anything runs.

use super::turns::Item;
use super::*;
use crate::crew::db::{Card, Decision, Scope};
use crate::crew::def::{Access, Mode};
use crate::crew::driver::{self as agents, Decided};
use crate::crew::flow::Input;
use crate::crew::judge::{self, Facts, Ruling, Weighing};
use crate::crew::policy::{self, Auto, Care, OwnedKind, OwnedRequest, Verdict};
use crate::crew::record::paths::{paths_in_command, resolved};
use crate::crew::report::RefusedBy;
use anyhow::{Context, anyhow};
use serde_json::json;

const STOPPED: &str = "the user stopped the crew";
const FOREIGN: &str = "brings in code of a pull request or another address, which others may have written";
const NO_CHECK: &str = "no rule of frag and no check of its agent knows it";
const OUTSIDE: &str = "it edits a file outside the project";
const FOREIGN_TOOL: &str = "uses a tool of another server, of which frag knows only the name";
/// What a role is told behind the reason of a refusal in `auto`.
const SAFER: &str = "Do it in a safer way that needs no permission, or go on without it and say so at the end. Do not try to get around this.";
/// So many refusals of the judge one after another, or in one turn, and the user is asked.
const IN_A_ROW: u32 = 3;
const IN_ALL: u32 = 20;

/// Lets a model think in a thread of its own. The agents are read on meanwhile.
fn aside(think: impl FnOnce() + Send + 'static) {
    #[cfg(test)]
    think();
    #[cfg(not(test))]
    std::thread::Builder::new().name("crew judge".into()).spawn(think).map(drop).unwrap_or_default();
}

/// What the user allowed a role until the crew ends. It is kept with the crew, as its process can end long before.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Grant {
    Command { line: String, cwd: PathBuf },
    /// Edits of files that lie in this folder itself.
    Folder(PathBuf),
}

/// By the role and its agent.
pub(super) type Grants = BTreeMap<String, BTreeMap<AgentKind, Vec<Grant>>>;

/// One that cannot be read is none: the user is asked again.
pub(super) fn read_grants<'de, D: serde::Deserializer<'de>>(stored: D) -> Result<Grants, D::Error> {
    let roles = serde_json::Value::deserialize(stored)?;
    let mut grants = Grants::new();
    for (role, agents) in roles.as_object().into_iter().flatten() {
        for (agent, list) in agents.as_object().into_iter().flatten() {
            let Ok(agent) = serde_json::from_value(json!(agent)) else { continue };
            let list = list.as_array().into_iter().flatten().filter_map(|grant| serde_json::from_value(grant.clone()).ok());
            grants.entry(role.clone()).or_default().insert(agent, list.collect());
        }
    }
    Ok(grants)
}

impl Grant {
    /// What an answer for the whole crew allows. Nothing where frag cannot say what the same request would be, or cannot
    /// write it down. Nor where each edit is a question: `project` and `closed` tell where that is.
    fn of(request: &OwnedRequest, project: &Path, closed: &[PathBuf], home: &Path) -> Vec<Self> {
        let asks = |real: &Path| policy::guarded(real.strip_prefix(project).unwrap_or(real)) || closed.iter().any(|place| policy::below(real, place));
        // Where a write arrives, also through a link to a file that is not there yet.
        let real = |path: &Path| policy::resolve(Path::new("/"), path);
        match &request.kind {
            OwnedKind::Command(_) if request.cwd.to_str().is_none() => Vec::new(),
            // The same words can lead to another login the next time.
            OwnedKind::Command(_) if policy::reads_login(&request.as_request(project, closed)) => Vec::new(),
            // By its words too: a folder that is not there yet resolves to nothing.
            OwnedKind::Command(line) if line.split(|c: char| c.is_whitespace() || "'\"=;|&<>()`".contains(c)).any(|word| policy::guarded(Path::new(word)))
                || paths_in_command(line, &request.cwd, home).iter().any(|path| asks(path) || real(path).is_none_or(|real| asks(&real))) => Vec::new(),
            OwnedKind::Command(line) => vec![Self::Command { line: line.clone(), cwd: request.cwd.clone() }],
            OwnedKind::Edit(paths) => {
                let folder = |path: &PathBuf| {
                    let named = resolved(&request.cwd.join(path)).into_iter().next()?;
                    let real = real(&named)?;
                    if asks(&named) || asks(&real) || !real.parent()?.is_dir() { return None; }
                    real.parent().filter(|folder| folder.to_str().is_some()).map(Path::to_path_buf)
                };
                paths.iter().map(folder).collect::<Option<Vec<_>>>().unwrap_or_default().into_iter().map(Self::Folder).collect()
            }
            _ => Vec::new(),
        }
    }
}

/// A request without an answer, and its card if the user has to give it.
pub(super) struct Open {
    pub request: OwnedRequest,
    escalated: bool,
    card: Option<i64>,
    /// What a yes for the crew allowed when the card was shown.
    grants: Vec<Grant>,
    /// The yes to it, while the agent has not got that. Nothing counts before.
    told: Option<Told>,
    /// The judge has it. Without that and a card the agent gets its answer just now.
    weighing: Option<Weighing>,
}

struct Told { answer: Option<Answer>, paths: Vec<PathBuf> }

/// A request that the agent's own check decides, with the paths it names. Nothing of it counts before it runs.
pub(super) struct Left {
    pub request: OwnedRequest,
    pub paths: Vec<PathBuf>,
}

/// The user's answer on its way to the agent.
struct Answer {
    card: i64,
    /// The command that brought it.
    command: Option<i64>,
    decision: Decision,
    scope: Scope,
    /// What a yes for the crew allows from now on.
    grants: Vec<Grant>,
}

/// An action as the card shows it.
pub fn describe(request: &OwnedRequest) -> String {
    match &request.kind {
        OwnedKind::Command(line) => line.clone(),
        OwnedKind::Read(path) => format!("read {}", path.display()),
        OwnedKind::Edit(paths) => format!("change {}", paths.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join(", ")),
        OwnedKind::Tool { server, name } => format!("use the tool {name} of {server}"),
        OwnedKind::Network(target) => format!("connect to {target}"),
        OwnedKind::Delegate => "start a subagent".into(),
        OwnedKind::Skill(name) => format!("load the skill {name}"),
        OwnedKind::Unknown => "do something frag does not know".into(),
    }
}

/// Whether a skill is the user's own or of a plugin, and only text. Claude runs commands that stand in a skill (`!` before
/// a backtick) while it loads it, and frag does not know that it asks before. `name` can have arguments behind it.
fn quiet_skill(claude: &Path, project: &Path, name: &str) -> bool {
    let name = name.split_whitespace().next().unwrap_or_default().trim_start_matches('/');
    let (plugin, name) = name.split_once(':').map_or((None, name), |(plugin, name)| (Some(plugin), name));
    let plain = |name: &str| !name.is_empty() && name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
    if !plain(name) || !plugin.is_none_or(plain) { return false; }
    // One of the project, or an old command, could be meant by the same name.
    let is = |path: PathBuf| path.symlink_metadata().is_ok();
    let theirs = |folder: &Path| is(folder.join("skills").join(name)) || is(folder.join("commands"));
    if is(claude.join("commands")) || project.ancestors().map(|folder| folder.join(".claude")).any(|folder| folder != claude && theirs(&folder)) { return false; }
    let entries = |folder: PathBuf| std::fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()).take(500);
    // plugins/cache/<marketplace>/<plugin>/<version>/skills/<name>
    let mut found: Vec<PathBuf> = entries(claude.join("plugins/cache")).flat_map(entries)
        .filter(|folder| plugin.is_none_or(|plugin| folder.file_name().is_some_and(|own| own == plugin)))
        .flat_map(entries).map(|version| version.join("skills").join(name).join("SKILL.md")).filter(|file| file.is_file()).collect();
    if plugin.is_none() { found.extend(Some(claude.join("skills").join(name).join("SKILL.md")).filter(|file| file.is_file())); }
    let text_only = |file: &PathBuf| std::fs::metadata(file).is_ok_and(|meta| meta.len() < 1024 * 1024) && std::fs::read_to_string(file).is_ok_and(|text| !text.contains("!`") && !text.contains("`!"));
    !found.is_empty() && found.iter().all(text_only)
}

/// Entries of a folder that are looked at for who made them.
const MAX_MADE: usize = 5_000;
/// Milliseconds that the time of a new file can lie behind the clock.
const CLOCK: i64 = 20;
/// Milliseconds after which nobody can say any more that only a command of the crew was at work.
const LONG: i64 = 15 * 60_000;

/// What a tool of the crew did, and when.
pub(super) struct Run { from: i64, to: i64, text: String, looks: std::cell::OnceCell<bool> }

/// By which name a command has to know a path to have made it: that of the entry of a temporary folder, or of the second folder
/// below home, as in `~/Work/review`.
fn own_folder(path: &Path, home: &Path) -> Option<PathBuf> {
    let (base, deep) = match path.strip_prefix(home) {
        Ok(_) => (home.to_owned(), 2),
        Err(_) => ([std::env::temp_dir(), "/tmp".into(), "/var/tmp".into()].into_iter().find(|temp| path.starts_with(temp))?, 1),
    };
    let rest: PathBuf = path.strip_prefix(&base).ok()?.components().take(deep).collect();
    (rest.components().count() == deep).then(|| base.join(rest))
}

/// Whether a text names a folder, or something in it, as a shell or a tool would.
fn names_folder(text: &str, folder: &Path, home: &Path) -> bool {
    let mut names = vec![folder.to_string_lossy().into_owned()];
    if let Ok(rest) = folder.strip_prefix(home) { names.extend(["~", "$HOME", "${HOME}"].map(|home| format!("{home}/{}", rest.display()))); }
    let ends = |rest: &str| !rest.starts_with(|c: char| c.is_alphanumeric() || "_-.".contains(c));
    names.iter().any(|name| text.match_indices(name.as_str()).any(|(at, _)| ends(&text[at + name.len()..])))
}

impl Runner {
    /// `escalated`: it would run outside the agent's sandbox. That its text is harmless is then not enough.
    pub(super) fn request(&mut self, role: &str, id: String, request: OwnedRequest, escalated: bool) -> Result<()> {
        // The same number again: nobody waits for the answer to the earlier request.
        if let Some(earlier) = self.take_request(role, &id) { self.withdraw(&earlier)?; }
        let Some(turn) = &self.live(role).turn else {
            let reason = "no turn of this role runs";
            return self.refuse(role, &id, &request, reason, RefusedBy::Frag(reason.into()));
        };
        if turn.item != Some(Item::Own) && self.flow.stopped() {
            return self.refuse(role, &id, &request, STOPPED, RefusedBy::User("stopped".into()));
        }
        let verdict = self.verdict(role, &request, escalated);
        if let Verdict::Refuse(reason) = verdict {
            return self.refuse(role, &id, &request, reason, policy_refusal(reason));
        }
        let grants = if escalated { Vec::new() } else { self.grants(&request) };
        let agent = self.agent(role);
        // What was allowed for the crew in a stricter mode is asked again in `auto`, which asks only about what may never pass by itself.
        let granted = self.def.mode != Mode::Auto && !grants.is_empty() && self.runtime.grants.get(role).and_then(|agents| agents.get(&agent))
            .is_some_and(|allowed| grants.iter().all(|grant| allowed.contains(grant)));
        match verdict {
            Verdict::Weigh(why, care) => self.weigh(role, id, request, escalated, (why, care), true),
            // No check stands behind an edit of these two, so in `auto` the judge looks at one outside the project.
            Verdict::Agent if !granted && self.def.mode == Mode::Auto && self.agent(role) != AgentKind::Claude && matches!(request.kind, OwnedKind::Edit(_)) =>
                self.weigh(role, id, request, escalated, (OUTSIDE, Care::Judge), true),
            Verdict::Agent if !granted && self.agent(role) != AgentKind::Claude && matches!(request.kind, OwnedKind::Edit(_)) => {
                self.ask(role, &id, request, escalated)?;
                self.answer_agent(role, id, agents::Decision::Ask)
            }
            // Nothing stands behind Antigravity, so there the user decides.
            Verdict::Agent if !granted && self.agent(role) != AgentKind::Agy => self.release(role, id, request, agents::Decision::Agent, None),
            Verdict::Card | Verdict::Agent if !granted => {
                self.ask(role, &id, request, escalated)?;
                self.answer_agent(role, id, agents::Decision::Ask)
            }
            _ => self.release(role, id, request, agents::Decision::Allow, None),
        }
    }

    fn grants(&self, request: &OwnedRequest) -> Vec<Grant> { Grant::of(request, self.recorder.project(), &self.closed, &self.paths.home) }

    /// What the present mode says, and in `auto` who wrote the code a command brings here. Neither the policy nor the agent's
    /// check can tell that, and later commands run it.
    fn verdict(&self, role: &str, request: &OwnedRequest, escalated: bool) -> Verdict {
        match self.permission(role, request, escalated) {
            Verdict::Allow | Verdict::Agent | Verdict::Weigh(_, Care::Word | Care::Judge | Care::Code) if self.def.mode == Mode::Auto && !self.new_code(role, request).is_empty() => Verdict::Weigh(FOREIGN, Care::Ask),
            verdict => verdict,
        }
    }

    /// What `auto` does with a request that the table neither allows nor refuses.
    fn in_auto(&self, role: &str, request: &OwnedRequest, known: &policy::Request, escalated: bool, verdict: Verdict) -> Verdict {
        let agent = self.agent(role);
        let sandboxed = agent == AgentKind::Codex && !escalated && matches!(request.kind, OwnedKind::Command(_)) && !policy::removes(known);
        let runs = std::cell::OnceCell::new();
        match policy::in_auto(known, &|path| self.made(path, runs.get_or_init(|| self.runs()))) {
            Auto::Free => Verdict::Allow,
            Auto::Ordinary if self.edits_own(role, request, known) => Verdict::Allow,
            // Claude's own check, or the sandbox of Codex, stands behind what is only unclear or outside the project.
            Auto::Listed(_, Care::Split) if verdict == Verdict::Agent && (agent == AgentKind::Claude && !escalated || sandboxed) => Verdict::Agent,
            // Claude's own check or the sandbox of Codex stands behind it. `request` gives an edit of the others to the judge.
            Auto::Ordinary if sandboxed || agent == AgentKind::Claude && !escalated || matches!(request.kind, OwnedKind::Edit(_)) => Verdict::Agent,
            Auto::Ordinary => Verdict::Weigh(NO_CHECK, Care::Judge),
            Auto::Listed(_, Care::Always) => Verdict::Card,
            Auto::Listed(..) if matches!(request.kind, OwnedKind::Tool { .. }) => Verdict::Weigh(FOREIGN_TOOL, if verdict == Verdict::Agent { Care::Judge } else { Care::Ask }),
            // Its own check sees what the crew did before.
            Auto::Listed(_, Care::Judge) if agent == AgentKind::Claude && !escalated => Verdict::Agent,
            // The table has found nothing worse than what Claude's own check would get, as a build folder that is taken away.
            Auto::Listed(why, Care::Ask) if verdict == Verdict::Agent && policy::removes(known) => if agent == AgentKind::Claude && !escalated { Verdict::Agent } else { Verdict::Weigh(why, Care::Judge) },
            Auto::Listed(why, care) => Verdict::Weigh(why, care),
        }
    }

    /// What the present mode says. No mode lets through by itself what frag does not know.
    fn permission(&self, role: &str, request: &OwnedRequest, escalated: bool) -> Verdict {
        let def = &self.def.roles[role];
        let auto = self.def.mode == Mode::Auto && def.access != Access::Read;
        // The commands of a skill are judged one by one later. Loading one of the user's is left to Claude's own check in `auto`.
        if let OwnedKind::Skill(name) = &request.kind && auto {
            let quiet = self.agent(role) == AgentKind::Claude && quiet_skill(self.paths.agent_root(AgentKind::Claude), self.recorder.project(), name);
            return if quiet { Verdict::Agent } else { Verdict::Weigh("loads a skill that can run commands at once", Care::Ask) };
        }
        // The role can say with a plain command or a file tool what it wants.
        if request.kind == OwnedKind::Unknown && auto { return Verdict::Weigh(policy::UNKNOWN, Care::Split); }
        if matches!(request.kind, OwnedKind::Skill(_) | OwnedKind::Unknown) && def.access != Access::Read { return Verdict::Card; }
        let judge = |request| policy::decide_request(self.def.mode, def.access, def.subagents, &request);
        let known = request.as_request(self.recorder.project(), &self.closed);
        match judge(known) {
            // A role that only reads may read what is nobody's secret, wherever it lies.
            Verdict::Refuse(_) if self.def.mode == Mode::Auto && def.access == Access::Read && policy::in_auto(&known, &|_| false) == Auto::Free => Verdict::Allow,
            Verdict::Agent if escalated && auto && self.edits_own(role, request, &known) => Verdict::Allow,
            // The paths of an edit say all that it does, in the sandbox or not.
            Verdict::Agent if escalated && matches!(request.kind, OwnedKind::Edit(_)) => Verdict::Agent,
            // The sandbox hides processes and ports, so looking at them has to leave it.
            Verdict::Allow if escalated && auto && policy::only_looks(&known) => Verdict::Allow,
            // The user decided so on 2026-12-23: a question at each run of the tests is one too many.
            Verdict::Allow if escalated && self.def.mode == Mode::Auto && policy::only_builds(&known) => Verdict::Allow,
            verdict @ (Verdict::Allow | Verdict::Agent) if escalated && auto => self.in_auto(role, request, &known, escalated, verdict),
            Verdict::Allow | Verdict::Agent if escalated => judge(policy::Request { kind: policy::Kind::Unknown, ..known }),
            verdict @ (Verdict::Card | Verdict::Agent) if auto => self.in_auto(role, request, &known, escalated, verdict),
            verdict => verdict,
        }
    }

    /// The pull requests whose code a command brings here, and that the user did not let through in this turn. In the next one
    /// there can be new code in the same.
    fn new_code(&self, role: &str, request: &OwnedRequest) -> BTreeSet<policy::Foreign> {
        let known = self.roles.get(role).and_then(|live| live.turn.as_ref()).map(|turn| &turn.foreign);
        policy::foreign_code(request).into_iter().filter(|code| known.is_none_or(|known| !code.is_among(known))).collect()
    }

    /// What the tools of the crew did, and from when to when they ran. The time a question waited for the user does not count.
    pub(super) fn runs(&self) -> Vec<Run> {
        let events = db::events(&self.store.conn, &self.session, 0).unwrap_or_default();
        let ends: BTreeMap<&str, i64> = events.iter().filter(|event| event.kind == Kind::ToolEnd).filter_map(|event| Some((event.payload["id"].as_str()?, event.at))).collect();
        let settled: Vec<(i64, bool)> = events.iter().filter(|event| event.kind == Kind::Settled).map(|event| (event.at, event.text.starts_with("allowed"))).collect();
        // Beside a subagent, a role or a build that runs for long the user works on.
        let writes = |event: &db::Event| event.kind == Kind::Tool && matches!(event.payload["name"].as_str(), Some("Bash" | "Edit" | "Write" | "NotebookEdit" | "commandExecution" | "fileChange"));
        events.iter().filter(|event| writes(event)).filter_map(|event| {
            let to = *ends.get(event.payload["id"].as_str()?)?;
            let mut from = event.at;
            for (at, allowed) in settled.iter().filter(|(at, _)| (event.at..=to).contains(at)) {
                if !allowed { return None; }
                from = from.max(*at);
            }
            (to - from <= LONG).then(|| Run { from: from - CLOCK, to, text: event.text.clone(), looks: std::cell::OnceCell::new() })
        }).collect()
    }

    /// What only looks makes nothing, and the user may work beside it.
    fn looks(&self, line: &str) -> bool {
        matches!(policy::classify(&policy::Request { kind: policy::Kind::Command(line), cwd: self.recorder.cwd(), project: self.recorder.project(), closed: &self.closed }),
            policy::Class::Read | policy::Class::Look | policy::Class::ReadOutside)
    }

    /// Whether the crew made a file or folder, with all that is in it: it came to be, and was changed, only while commands of
    /// the crew ran that name it or the folder it lies in. What was moved there keeps the time of its last change.
    pub(super) fn made(&self, path: &Path, runs: &[Run]) -> bool {
        let Some(name) = own_folder(path, &self.paths.home) else { return false };
        let ms = |time: std::io::Result<std::time::SystemTime>| Some(time.ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64);
        let times = |path: &Path| { let meta = path.symlink_metadata().ok()?; Some((ms(meta.created())?, ms(meta.modified())?)) };
        let Some((born, _)) = times(path) else { return false };
        let runs: Vec<&Run> = runs.iter().filter(|run| run.to >= born && names_folder(&run.text, &name, &self.paths.home) && !*run.looks.get_or_init(|| self.looks(&run.text))).collect();
        let during = |time: i64| runs.iter().any(|run| (run.from..=run.to).contains(&time));
        let own = |path: &Path| times(path).is_some_and(|(born, changed)| during(born) && during(changed));
        if !own(path) { return false; }
        let (mut folders, mut left) = (vec![path.to_owned()], MAX_MADE);
        while let Some(folder) = folders.pop() {
            if !folder.symlink_metadata().is_ok_and(|meta| meta.is_dir()) { continue; }
            let Ok(entries) = std::fs::read_dir(&folder) else { return false };
            for entry in entries {
                let Ok(entry) = entry else { return false };
                if left == 0 || !own(&entry.path()) { return false; }
                left -= 1;
                folders.push(entry.path());
            }
        }
        true
    }

    /// The highest folder around a path that came to be while a command of the crew ran that names it, as a worktree or a folder
    /// for drafts. What lies there is work of the crew, also if something else has changed it since. Never one of the project.
    fn began(&self, path: &Path, runs: &[Run]) -> Option<PathBuf> {
        let real = policy::resolve(Path::new("/"), path)?;
        let project = self.recorder.project();
        // What programs of the user keep is never a folder for work.
        if real.strip_prefix(&self.paths.home).is_ok_and(|rest| rest.as_os_str().to_string_lossy().starts_with('.')) { return None; }
        real.ancestors().take_while(|folder| own_folder(folder, &self.paths.home).is_some()).filter(|folder| {
            let Some(name) = own_folder(folder, &self.paths.home) else { return false };
            if folder.starts_with(project) || project.starts_with(folder) || !folder.is_dir() { return false; }
            let born = folder.metadata().and_then(|meta| meta.created()).ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok()).map(|time| time.as_millis() as i64);
            born.is_some_and(|born| runs.iter().any(|run| (run.from..=run.to).contains(&born) && names_folder(&run.text, &name, &self.paths.home) && !*run.looks.get_or_init(|| self.looks(&run.text))))
        }).last().map(Path::to_path_buf)
    }

    /// Whether an edit changes only files in such folders, and none that git or an agent reads as its own.
    fn edits_own(&self, role: &str, request: &OwnedRequest, known: &policy::Request) -> bool {
        let OwnedKind::Edit(paths) = &request.kind else { return false };
        if paths.is_empty() || self.def.roles[role].access != Access::Write || policy::stays_a_question(known, &|_| false).is_some() { return false; }
        let runs = self.runs();
        paths.iter().map(|path| request.cwd.join(path)).all(|path| {
            let Some(rest) = policy::resolve(Path::new("/"), &path).zip(self.began(&path, &runs)).and_then(|(real, folder)| real.strip_prefix(folder).map(Path::to_path_buf).ok()) else { return false };
            !policy::guarded(&rest) && !rest.components().any(|part| part.as_os_str() == ".git")
        })
    }

    /// The worktrees of the project's git that the crew has made. Codex may write there like in the project. It keeps the `.git` of
    /// such a folder as it is, but not that of one below it, so it is these and not the folder around them.
    pub(super) fn own_trees(&self) -> Vec<PathBuf> {
        let trees = crate::crew::record::worktrees(self.recorder.project());
        if trees.is_empty() { return trees; }
        let runs = self.runs();
        trees.into_iter().filter(|tree| self.began(tree, &runs).is_some()).collect()
    }

    /// What frag itself can tell the judge. None if the code it should read is not certain any more.
    fn facts(&self, request: &OwnedRequest, care: Care) -> Option<Facts> {
        let (known, OwnedKind::Command(line)) = (request.as_request(self.recorder.project(), &self.closed), &request.kind) else { return Some(Facts::default()) };
        if !matches!(care, Care::Code | Care::Ask) { return Some(Facts::default()); }
        let runs = self.runs();
        let made = paths_in_command(line, &request.cwd, &self.paths.home).iter().chain([&request.cwd]).filter_map(|path| self.began(path, &runs)).collect::<BTreeSet<_>>();
        let made: Vec<PathBuf> = made.into_iter().collect();
        let code = if care == Care::Code { policy::code(&known, &|path| self.made(path, &runs))? } else {
            match policy::only_takes_away(&known, &made).filter(|_| !made.is_empty()) { Some(code) => code, None => return Some(Facts::default()) }
        };
        Some(Facts { made, code: code.into_iter().map(|(path, text)| (path, self.scrubber.redact(&text).0)).collect() })
    }

    fn turn_id(&self, role: &str) -> i64 { self.roles.get(role).and_then(|live| live.turn.as_ref()).map_or(0, |turn| turn.id) }

    /// Shows a request to the user. Only one of a running turn can be answered.
    fn ask(&mut self, role: &str, id: &str, request: OwnedRequest, escalated: bool) -> Result<()> {
        if self.live(role).turn.is_none() { return Ok(()); }
        let (turn, what) = (self.turn_id(role), describe(&request));
        // In `auto` only what may never pass by itself is a question, so a yes counts once.
        let grants = if escalated || self.def.mode == Mode::Auto { Vec::new() } else { self.grants(&request) };
        let lasting = !grants.is_empty();
        let mut shown = request.clone();
        let mut add = |note: String| shown.agent_note = Some(match shown.agent_note.take() { Some(said) if !said.trim().is_empty() => format!("{said}\n{note}"), _ => note });
        // The names in the card can lead elsewhere, and a yes for the crew is for the real folder.
        if let OwnedKind::Edit(paths) = &request.kind {
            let named: Vec<PathBuf> = paths.iter().filter_map(|path| request.cwd.join(path).parent().map(Path::to_path_buf)).collect();
            let real: BTreeSet<String> = grants.iter().filter_map(|grant| match grant { Grant::Folder(folder) if !named.contains(folder) => Some(folder.display().to_string()), _ => None }).collect();
            if !real.is_empty() { add(format!("A yes for this crew is for files in {}.", real.into_iter().collect::<Vec<_>>().join(", "))); }
        }
        let code: Vec<String> = self.new_code(role, &request).into_iter().map(|code| code.name(&what)).collect();
        if !code.is_empty() {
            let note = format!("This brings in code from a pull request or another address ({}). Others may have written it, and later commands can run it.", code.join(", "));
            add(note);
        }
        let card = self.show(role, turn, &what, &Card::Permission { what: what.clone(), request: shown, lasting, summary: None })?;
        if let OwnedKind::Command(line) = &request.kind { self.explain(card, line, &request.cwd)?; }
        if let Some(turn) = &mut self.live(role).turn { turn.requests.insert(id.into(), Open { request, escalated, card: Some(card), grants, told: None, weighing: None }); }
        Ok(())
    }

    /// Has the command of a card put into plain words. The card does not wait for it.
    fn explain(&mut self, card: i64, line: &str, cwd: &Path) -> Result<()> {
        let Some((explaining, think)) = judge::explain(&self.explain, card, &self.scrubber.redact(line).0, cwd) else { return Ok(()) };
        self.explaining.push(explaining);
        self.after_commit(move |_| { aside(think); Ok(()) })
    }

    /// Writes what the model has explained meanwhile to the cards that are still open.
    fn take_summaries(&mut self) -> Result<bool> {
        if self.explaining.is_empty() { return Ok(false); }
        let open: BTreeSet<i64> = db::cards(&self.store.conn, &self.session)?.into_iter().map(|(id, ..)| id).collect();
        let mut found = Vec::new();
        self.explaining.retain(|explaining| match explaining.summary() {
            _ if !open.contains(&explaining.card) => false,
            None => true,
            // Without an explanation the command alone has to do.
            Some(summary) => { found.extend(summary.ok().map(|text| (explaining.card, text))); false }
        });
        for (card, text) in &found { db::explain_card(&self.store.conn, *card, text)?; }
        Ok(!found.is_empty())
    }

    /// Lets the judge decide, or the user if it has refused too often. `waits`: the agent does not know yet that it has to wait.
    fn weigh(&mut self, role: &str, id: String, request: OwnedRequest, escalated: bool, (why, care): (&'static str, Care), waits: bool) -> Result<()> {
        let action = describe(&request);
        let place = format!("{}\n{action}", request.cwd.display());
        let words = judge::words(&db::events(&self.store.conn, &self.session, 0)?, &self.scrubber);
        let facts = self.facts(&request, care);
        let Some(turn) = &self.live(role).turn else { return Ok(()) };
        let card = |this: &mut Self, id: String, request| {
            this.ask(role, &id, request, escalated)?;
            if waits { this.answer_agent(role, id, agents::Decision::Ask) } else { Ok(()) }
        };
        if turn.denied_in_a_row >= IN_A_ROW || turn.denied >= IN_ALL { return card(self, id, request); }
        // Until the user says something new the same action gets the same answer.
        if let Some((reason, said)) = turn.denied_actions.get(&place).cloned() && said == words.messages { return self.deny(role, &id, &request, &reason, said); }
        if care == Care::Split { return self.deny(role, &id, &request, &format!("{why}; use a plain command or a file tool, one step at a time"), words.messages); }
        // The same code in the same command is read once.
        if care == Care::Code && let Some(facts) = &facts && let Some((seen, said, text)) = turn.read_code.get(&place).cloned() && seen == *facts && said == words.messages {
            if let Some(turn) = &mut self.live(role).turn { turn.let_through.insert(id.clone(), text); }
            return self.release(role, id, request, agents::Decision::Allow, None);
        }
        let Some((facts, prompt)) = facts.and_then(|facts| judge::prompt(&words, &self.scrubber.redact(&action).0, &request.cwd, why, care, &facts).map(|prompt| (facts, prompt))) else {
            if matches!(care, Care::Ask | Care::Code) { return card(self, id, request); }
            return self.deny(role, &id, &request, &format!("{why}, and it is too long to be checked; use smaller steps"), words.messages);
        };
        let (weighing, think) = judge::weigh(&self.judge, prompt, words, facts, why, care);
        if let Some(turn) = &mut self.live(role).turn { turn.requests.insert(id.clone(), Open { request, escalated, card: None, grants: Vec::new(), told: None, weighing: Some(weighing) }); }
        self.after_commit(move |_| { aside(think); Ok(()) })?;
        if waits { self.answer_agent(role, id, agents::Decision::Ask) } else { Ok(()) }
    }

    /// Takes what the judge has decided meanwhile.
    pub(super) fn take_rulings(&mut self) -> Result<bool> {
        let mut found = Vec::new();
        for (role, live) in &mut self.roles {
            for (id, open) in live.turn.iter_mut().flat_map(|turn| &mut turn.requests) {
                // In another mode nobody waits for the judge.
                let left = (self.def.mode != Mode::Auto && open.weighing.is_some()).then(|| Err(anyhow!("the mode has changed")));
                if let Some(ruling) = left.or_else(|| open.weighing.as_ref().and_then(Weighing::ruling)) && let Some(weighing) = open.weighing.take() {
                    found.push((role.clone(), id.clone(), open.request.clone(), open.escalated, weighing, ruling));
                }
            }
        }
        let moved = self.take_summaries()? || !found.is_empty();
        for (role, id, request, escalated, weighing, ruling) in found { self.ruled(&role, id, request, escalated, &weighing, ruling)?; }
        Ok(moved)
    }

    fn ruled(&mut self, role: &str, id: String, request: OwnedRequest, escalated: bool, weighing: &Weighing, ruling: Result<Ruling>) -> Result<()> {
        // The mode, the role or what the files are may have changed since. Only what is still the same question has this answer.
        match self.verdict(role, &request, escalated) {
            Verdict::Weigh(why, care) if (why, care) == (weighing.why, weighing.care) => {}
            // Nothing on the list: it had to be weighed because its agent has no check, or frag no copy.
            Verdict::Allow | Verdict::Agent if self.def.mode == Mode::Auto => {}
            Verdict::Refuse(reason) => {
                self.take_request(role, &id);
                return self.refuse(role, &id, &request, reason, policy_refusal(reason));
            }
            Verdict::Allow => return self.release(role, id, request, agents::Decision::Allow, None),
            _ => return self.ask(role, &id, request, escalated),
        }
        // The user has written meanwhile, and that can take back what they said before.
        if judge::words(&db::events(&self.store.conn, &self.session, 0)?, &self.scrubber).messages != weighing.words.messages {
            return self.weigh(role, id, request, escalated, (weighing.why, weighing.care), false);
        }
        // What was read has to be what runs.
        if weighing.facts != Facts::default() && self.facts(&request, weighing.care).as_ref() != Some(&weighing.facts) {
            return self.weigh(role, id, request, escalated, (weighing.why, weighing.care), false);
        }
        match ruling {
            Ok(Ruling::Allow { why, quote }) => {
                let text = if quote.is_empty() { format!("allowed by frag's check: {why}") } else { format!("allowed: you asked for it (\"{quote}\")") };
                if let Some(turn) = &mut self.live(role).turn {
                    if weighing.care == Care::Code { turn.read_code.insert(format!("{}\n{}", request.cwd.display(), describe(&request)), (weighing.facts.clone(), weighing.words.messages.clone(), text.clone())); }
                    turn.let_through.insert(id.clone(), text);
                }
                self.release(role, id, request, agents::Decision::Allow, None)
            }
            // The user can still want it.
            _ if matches!(weighing.care, Care::Ask | Care::Code) => self.ask(role, &id, request, escalated),
            Ok(Ruling::Deny(said)) => self.deny(role, &id, &request, &format!("{}: {said}", weighing.why), weighing.words.messages.clone()),
            Err(error) => self.deny(role, &id, &request, &format!("{}, and the check of it failed: {error:#}", weighing.why), weighing.words.messages.clone()),
        }
    }

    /// Refuses with a reason, so that the role finds another way. `said`: what the user had written then.
    fn deny(&mut self, role: &str, id: &str, request: &OwnedRequest, reason: &str, said: Vec<String>) -> Result<()> {
        self.take_request(role, id);
        if let Some(turn) = &mut self.live(role).turn {
            turn.denied += 1;
            turn.denied_in_a_row += 1;
            turn.denied_actions.insert(format!("{}\n{}", request.cwd.display(), describe(request)), (reason.into(), said));
        }
        self.refuse(role, id, request, &format!("{reason}. {SAFER}"), RefusedBy::Frag(reason.into()))
    }

    /// Lets an action run.
    fn release(&mut self, role: &str, id: String, request: OwnedRequest, decision: agents::Decision, answer: Option<Answer>) -> Result<()> {
        let paths = self.named_files(&request);
        if let Some(answer) = &answer { db::answering(&self.store.conn, answer.card)?; }
        self.tell(role, id, request, paths, decision, answer)
    }

    /// The files that an action names.
    fn named_files(&self, request: &OwnedRequest) -> Vec<PathBuf> {
        match &request.kind {
            OwnedKind::Edit(paths) => paths.iter().map(|path| request.cwd.join(path)).collect(),
            OwnedKind::Command(line) => paths_in_command(line, &request.cwd, &self.paths.home),
            _ => Vec::new(),
        }
    }

    /// Gives the agent the answer to a request. What comes of it is written only when the agent has it: before that
    /// nothing is allowed or refused. `paths`: what the action names.
    fn tell(&mut self, role: &str, id: String, request: OwnedRequest, paths: Vec<PathBuf>, decision: agents::Decision, answer: Option<Answer>) -> Result<()> {
        let role = role.to_owned();
        self.after_commit(move |this| {
            let told = this.decide(&role, &id, decision.clone());
            this.atomic(|this| match (told, decision) {
                (Err(error), _) => {
                    if let Some(turn) = &mut this.live(&role).turn { turn.not_run.insert(describe(&request)); }
                    this.not_told(&role, &id, answer.as_ref(), &error)
                }
                // The agent's own sandbox or check would decide, but there is none. What Claude's check gives back is for the user,
                // whose own rules can ask for that.
                (Ok(Decided::Card), _) if answer.is_none() && this.def.mode == Mode::Auto && this.agent(&role) != AgentKind::Claude => this.weigh(&role, id, request, false, (NO_CHECK, Care::Judge), false),
                (Ok(Decided::Card), _) if answer.is_none() => this.ask(&role, &id, request, false),
                (Ok(Decided::Card | Decided::Refused), _) => {
                    let why = "the agent cannot take a yes to this";
                    this.end_request(&role, &id, answer.as_ref(), &format!("refused: {why}"), &Err(anyhow!(why)))
                }
                (Ok(Decided::Answered), agents::Decision::Deny { reason }) => {
                    if let Some(turn) = &mut this.live(&role).turn { turn.told.push(reason.clone()); }
                    this.refused_request(&role, &describe(&request), RefusedBy::User(reason.clone()), &request)?;
                    this.end_request(&role, &id, answer.as_ref(), &format!("refused: {reason}"), &Ok(()))
                }
                (Ok(Decided::Left), _) => {
                    if let Some(turn) = &mut this.live(&role).turn { turn.left.insert(id, Left { request, paths }); }
                    Ok(())
                }
                (Ok(Decided::Later), _) => {
                    let Some(turn) = &mut this.live(&role).turn else { return Ok(()) };
                    let open = turn.requests.entry(id).or_insert_with(|| Open { request, escalated: false, card: None, grants: Vec::new(), told: None, weighing: None });
                    open.told = Some(Told { answer, paths });
                    Ok(())
                }
                (Ok(Decided::Answered), _) => this.has_yes(&role, &id, &request, paths, answer),
            })
        })
    }

    /// The agent has got the yes that waited for it.
    pub(super) fn delivered(&mut self, role: &str, id: &str) -> Result<()> {
        let open = self.live(role).turn.as_mut().and_then(|turn| turn.requests.get_mut(id));
        let Some((request, Told { answer, paths })) = open.and_then(|open| Some((open.request.clone(), open.told.take()?))) else { return Ok(()) };
        self.has_yes(role, id, &request, paths, answer)
    }

    /// Writes what a yes means, once the agent has it.
    fn has_yes(&mut self, role: &str, id: &str, request: &OwnedRequest, paths: Vec<PathBuf>, answer: Option<Answer>) -> Result<()> {
        if let Some(turn) = &mut self.live(role).turn && let Some(text) = turn.let_through.remove(id) {
            turn.denied_in_a_row = 0;
            turn.foreign.extend(policy::foreign_code(request));
            let turn = self.turn_id(role);
            self.event(Entry::new(Kind::Settled, &text).role(role).parent(turn))?;
        }
        if answer.is_some() && let Some(turn) = &mut self.live(role).turn { turn.foreign.extend(policy::foreign_code(request)); }
        self.approved(role, id, request, paths)?;
        let lasting = answer.as_ref().is_some_and(|answer| answer.scope == Scope::Crew);
        if let Some(Answer { scope: Scope::Crew, grants, .. }) = &answer {
            // Each use of a stored one comes through `grants` too, so none counts where each edit is a question.
            let (agent, grants) = (self.agent(role), grants.clone());
            self.runtime.grants.entry(role.to_owned()).or_default().entry(agent).or_default().extend(grants);
        }
        self.end_request(role, id, answer.as_ref(), if lasting { "allowed until the crew ends" } else { "allowed once" }, &Ok(()))
    }

    /// What follows from a yes, once for each call.
    pub(super) fn approved(&mut self, role: &str, id: &str, request: &OwnedRequest, paths: Vec<PathBuf>) -> Result<()> {
        self.command_allowed(role, id, request, &paths);
        let Some(turn) = &mut self.live(role).turn else { return Ok(()) };
        turn.not_run.remove(&describe(request));
        turn.named.extend(paths.iter().cloned());
        let job = turn.todo.job;
        self.update_seen(role, job, |seen| seen.facts.allowed(&describe(request))).map(drop)
    }

    /// Ends a request, its card and the command that answered it.
    fn end_request(&mut self, role: &str, id: &str, answer: Option<&Answer>, text: &str, outcome: &Result<()>) -> Result<()> {
        let open = self.take_request(role, id);
        let Some(answer) = answer else { return open.map_or(Ok(()), |open| self.withdraw(&open)) };
        // The user has looked, so the judge may refuse again.
        if let Some(turn) = &mut self.live(role).turn {
            (turn.denied, turn.denied_in_a_row) = (0, 0);
            turn.denied_actions.clear();
        }
        self.settle(answer.card, outcome.is_ok().then_some(&answer.decision), text)?;
        answer.command.map_or(Ok(()), |command| db::finish(&self.store.conn, command, outcome))
    }

    /// The agent did not get its answer, for example because it does not wait for it any more.
    fn not_told(&mut self, role: &str, id: &str, answer: Option<&Answer>, error: &anyhow::Error) -> Result<()> {
        let why = format!("no answer was possible: {error:#}");
        // Agy takes back all that it asked at the same time once one of it is refused. Without a word of the user that is no failure.
        if answer.is_some() || !self.cancelled(role, id) { self.event(Entry::new(Kind::Error, &why).role(role))?; }
        self.end_request(role, id, answer, "withdrawn", &Err(anyhow!(why)))
    }

    /// Gives the agent an answer that the user did not give, once everything about it is written down.
    fn answer_agent(&mut self, role: &str, id: String, decision: agents::Decision) -> Result<()> {
        let role = role.to_owned();
        self.after_commit(move |this| match this.decide(&role, &id, decision) {
            Ok(_) => Ok(()),
            Err(error) => this.atomic(|this| this.not_told(&role, &id, None, &error)),
        })
    }

    /// Whether the agent itself has taken a request back.
    fn cancelled(&self, role: &str, id: &str) -> bool {
        self.roles.get(role).is_some_and(|live| live.events.iter().any(|event| matches!(event, DriverEvent::PermissionCancelled { id: gone } if gone == id)))
    }

    /// Gives an answer to the agent now, unless it needs none any more.
    pub(super) fn decide(&mut self, role: &str, id: &str, decision: agents::Decision) -> Result<Decided> {
        read_ahead(&mut self.roles);
        ensure!(!self.taken_back(role, id), "the agent does not wait for it any more");
        self.live(role).process.as_mut().context("the agent does not run")?.driver.decide(&id.to_owned(), decision)
    }

    /// Whether the agent said that it needs no answer, and `listen` has not come to that yet.
    fn taken_back(&self, role: &str, id: &str) -> bool {
        self.roles.get(role).is_some_and(|live| live.events.iter().any(|event| match event {
            DriverEvent::PermissionCancelled { id: gone } => gone == id,
            DriverEvent::Exited { .. } => true,
            _ => false,
        }))
    }

    fn refuse(&mut self, role: &str, id: &str, request: &OwnedRequest, reason: &str, by: RefusedBy) -> Result<()> {
        if let Some(turn) = &mut self.live(role).turn { turn.told.push(reason.into()); }
        self.refused_request(role, &describe(request), by, request)?;
        self.answer_agent(role, id.to_owned(), agents::Decision::Deny { reason: reason.into() })
    }

    fn take_request(&mut self, role: &str, id: &str) -> Option<Open> {
        self.live(role).turn.as_mut()?.requests.remove(id)
    }

    /// Settles every open permission that the new mode forbids.
    pub(super) fn withdraw_forbidden_permissions(&mut self) -> Result<()> {
        let mut forbidden = Vec::new();
        for (role, live) in &self.roles {
            let Some(turn) = &live.turn else { continue };
            for (id, open) in &turn.requests {
                if let Verdict::Refuse(reason) = self.permission(role, &open.request, open.escalated) {
                    forbidden.push((role.clone(), id.clone(), reason));
                }
            }
        }
        for (role, id, reason) in forbidden {
            if let Some(open) = self.take_request(&role, &id) {
                self.withdraw_permission(&role, &id, &open, reason)?;
            }
        }
        Ok(())
    }

    fn withdraw_permission(&mut self, role: &str, id: &str, open: &Open, reason: &str) -> Result<()> {
        self.refuse(role, id, &open.request, reason, policy_refusal(reason))?;
        if let Some(card) = open.card {
            self.settle(card, None, &format!("withdrawn: {reason}"))?;
        }
        self.not_delivered(open, reason)
    }

    /// Asks the user.
    pub(super) fn show(&mut self, role: &str, turn: i64, text: &str, card: &Card) -> Result<i64> {
        let id = db::add_card(&self.store.conn, &self.session, role, turn, card)?;
        let event = Entry::new(Kind::Card, text).role(role);
        let event = match card {
            Card::QuotaWarning { job, alternative, reset, .. } => {
                let answers: Vec<&str> = [("use-alternative", alternative.is_some()), ("once", true), ("wait", reset.is_some())]
                    .into_iter().filter(|(_, there)| *there).map(|(answer, _)| answer).collect();
                event.job(Some(*job)).with(json!({"card": id, "answers": answers.join("|")}))
            }
            _ => event.with(json!({"card": id})),
        };
        self.event(event)?;
        Ok(id)
    }

    pub(super) fn settle(&self, card: i64, answer: Option<&Decision>, text: &str) -> Result<()> {
        db::settle(&self.store.conn, card, answer)?;
        self.event(Entry::new(Kind::Settled, text).with(json!({"card": card})))?;
        Ok(())
    }

    /// Nobody waits for this answer any more.
    pub(super) fn withdraw(&self, open: &Open) -> Result<()> {
        if let Some(card) = open.card { self.settle(card, None, "withdrawn")?; }
        self.not_delivered(open, "the agent does not wait for it any more")
    }

    /// Ends the command of an answer that waited for the agent and never came to it.
    fn not_delivered(&self, open: &Open, why: &str) -> Result<()> {
        let command = open.told.as_ref().and_then(|told| told.answer.as_ref()?.command);
        command.map_or(Ok(()), |command| db::finish(&self.store.conn, command, &Err(anyhow!("no answer was possible: {why}"))))
    }

    /// The user's answer to a card.
    pub(super) fn answer(&mut self, card: i64, decision: Decision, scope: Scope) -> Result<()> {
        let cards = db::cards(&self.store.conn, &self.session)?;
        let (_, role, found) = cards.into_iter().find(|(id, ..)| *id == card).with_context(|| format!("no open question {card}"))?;
        ensure!(matches!(found, Card::QuotaWarning { .. }) || matches!(decision, Decision::Allow | Decision::Deny { .. }),
            "this decision is for a quota warning");
        let yes = decision == Decision::Allow;
        match found {
            Card::QuotaWarning { .. } => {
                ensure!(scope == Scope::Once, "this choice is for one job");
                self.quota_answer(card, &found, &decision)
            }
            Card::Rounds => {
                let open: Vec<JobId> = self.flow.open().map(|(id, _)| id).collect();
                self.flow.apply(Input::MoreRounds(yes))?;
                for id in open {
                    if self.flow.job(id).is_none() { self.drop_job(id)?; }
                }
                self.settle(card, Some(&decision), if yes { "go on" } else { "stop" })?;
                if !yes { self.notice("The crew stopped after three rounds of jobs. The jobs that waited will not run.")?; }
                Ok(())
            }
            Card::Goal { .. } => self.goal_answer(card, &decision),
            Card::Quota { .. } => self.quota_card(card, &decision),
            Card::Permission { lasting, .. } => {
                ensure!(!yes || scope == Scope::Once || lasting, "this can only be allowed once");
                self.permit(&role, card, decision, scope)
            }
        }
    }

    fn permit(&mut self, role: &str, card: i64, decision: Decision, scope: Scope) -> Result<()> {
        let stopped = self.flow.stopped();
        let turn = self.live(role).turn.as_ref().filter(|turn| turn.item == Some(Item::Own) || !stopped);
        let found = turn.and_then(|turn| turn.requests.iter().find(|(_, open)| open.card == Some(card) && open.told.is_none()));
        let (id, request, escalated, grants) = found.map(|(id, open)| (id.clone(), open.request.clone(), open.escalated, open.grants.clone()))
            .with_context(|| format!("no open question {card}"))?;
        ensure!(!self.taken_back(role, &id), "no open question {card}");
        // The mode or the role may have changed since.
        if let Verdict::Refuse(reason) = self.permission(role, &request, escalated) {
            let Some(open) = self.take_request(role, &id) else { return Ok(()) };
            return self.withdraw_permission(role, &id, &open, reason);
        }
        // A link can lead elsewhere by now, and the card did not say so.
        ensure!(decision != Decision::Allow || scope == Scope::Once || self.grants(&request) == grants, "the folder is not the same any more, so this can only be allowed once");
        let answer = Answer { card, command: self.command.take(), decision: decision.clone(), scope, grants };
        match decision {
            Decision::UseAlternative | Decision::WaitForQuota => unreachable!("checked in answer"),
            Decision::Allow => self.release(role, id, request, agents::Decision::Allow, Some(answer)),
            Decision::Deny { reason } => {
                db::answering(&self.store.conn, card)?;
                self.tell(role, id, request, Vec::new(), agents::Decision::Deny { reason }, Some(answer))
            }
        }
    }
}

fn policy_refusal(reason: &str) -> RefusedBy {
    if reason.contains("plan mode") { RefusedBy::Mode } else { RefusedBy::Access }
}
