//! What the agents may do: the policy first, then the user, and the recorder before anything runs.

use super::turns::Item;
use super::*;
use crate::crew::calls;
use crate::crew::db::{Card, Decision, Scope};
use crate::crew::def::{Access, Mode};
use crate::crew::driver::{self as agents, Decided};
use crate::crew::explain;
use crate::crew::flow::Input;
use crate::crew::policy::{self, OwnedKind, OwnedRequest, Verdict};
use crate::crew::record::paths::{paths_in_command, resolved};
use crate::crew::report::RefusedBy;
use anyhow::{Context, anyhow};
use serde_json::json;

const STOPPED: &str = "the user stopped the work";

/// Lets a model think in a thread of its own. The agents are read on meanwhile.
pub(super) fn aside(think: impl FnOnce() + Send + 'static) {
    #[cfg(test)]
    think();
    #[cfg(not(test))]
    std::thread::Builder::new().name("crew explain".into()).spawn(think).map(drop).unwrap_or_default();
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
}

impl Open {
    /// The user or the policy said yes, and the agent has not got that.
    pub fn is_answered(&self) -> bool { self.told.is_some() }

    /// Counts the time of a yes that is on its way, and says how long it is.
    pub fn waits(&mut self, passed: i64) -> i64 {
        self.told.as_mut().map_or(0, |told| { told.waited += passed; told.waited })
    }
}

struct Told {
    answer: Option<Answer>,
    paths: Vec<PathBuf>,
    /// The seconds that it is on its way.
    waited: i64,
}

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
            let reason = "no turn runs that could need this";
            return self.refuse(role, &id, &request, reason, RefusedBy::Frag(reason.into()));
        };
        if turn.item != Some(Item::Own) && self.flow.stopped() {
            return self.refuse(role, &id, &request, STOPPED, RefusedBy::User("stopped".into()));
        }
        let verdict = self.permission(role, &request, escalated);
        if let Verdict::Refuse(reason) = verdict {
            return self.refuse(role, &id, &request, reason, policy_refusal(reason));
        }
        // What was allowed for the crew in a stricter mode is asked again in `auto`, which asks only what the agent's own check leaves to the user.
        let grants = if escalated || self.def.mode == Mode::Auto { Vec::new() } else { self.grants(&request) };
        let agent = self.agent(role);
        let granted = !grants.is_empty() && self.runtime.grants.get(role).and_then(|agents| agents.get(&agent))
            .is_some_and(|allowed| grants.iter().all(|grant| allowed.contains(grant)));
        match verdict {
            // Claude's hook tells of every call. The other two ask only what their own check leaves to the user.
            Verdict::Agent if !granted && agent == AgentKind::Claude => self.release(role, id, request, agents::Decision::Agent, None),
            Verdict::Card | Verdict::Agent if !granted => {
                self.ask(role, &id, request, escalated)?;
                self.answer_agent(role, id, agents::Decision::Ask)
            }
            _ => self.release(role, id, request, agents::Decision::Allow, None),
        }
    }

    fn grants(&self, request: &OwnedRequest) -> Vec<Grant> { Grant::of(request, self.recorder.project(), &self.closed, &self.paths.home) }

    /// What the present mode says.
    fn permission(&self, role: &str, request: &OwnedRequest, escalated: bool) -> Verdict {
        let def = &self.def.roles[role];
        let auto = self.def.mode == Mode::Auto && def.access != Access::Read;
        // One that wants to leave the sandbox of Agy is a line in a note.
        if self.def.mode != Mode::Bypass && request.noted_line().is_some_and(policy::starts_root) { return Verdict::Refuse(policy::NO_ROOT); }
        if auto && request.leaves_a_watch() { return Verdict::Refuse(policy::NO_WATCH); }
        // A server with the name of the one that a session of the other kind has is not frag's here.
        let foreign = matches!(&request.kind, OwnedKind::Tool { server, .. } if calls::is_server(server) && server != calls::server(self.def.solo));
        // Outside `auto` no mode lets through by itself what frag does not know.
        if !auto && (foreign || matches!(request.kind, OwnedKind::Skill(_) | OwnedKind::Unknown)) && def.access != Access::Read { return Verdict::Card; }
        let decide = |request| policy::decide_request(self.def.mode, def.access, def.subagents, &request);
        let mut known = request.as_request(self.recorder.project(), &self.closed);
        if foreign { known.kind = policy::Kind::Unknown; }
        match decide(known) {
            // A role that only reads may read what is nobody's secret, wherever it lies.
            Verdict::Refuse(reason) if self.def.mode == Mode::Auto && def.access == Access::Read && reason != policy::NO_ROOT && policy::only_shows(&known) => Verdict::Allow,
            Verdict::Allow if escalated && !auto => decide(policy::Request { kind: policy::Kind::Unknown, ..known }),
            verdict => verdict,
        }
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

    /// The worktrees of the project's git that the crew has made. Codex may write there like in the project. It keeps the `.git` of
    /// such a folder as it is, but not that of one below it, so it is these and not the folder around them.
    pub(super) fn own_trees(&self) -> Vec<PathBuf> {
        let trees = crate::crew::record::worktrees(self.recorder.project());
        if trees.is_empty() { return trees; }
        let runs = self.runs();
        trees.into_iter().filter(|tree| self.began(tree, &runs).is_some()).collect()
    }

    fn turn_id(&self, role: &str) -> i64 { self.roles.get(role).and_then(|live| live.turn.as_ref()).map_or(0, |turn| turn.id) }

    /// Shows a request to the user. Only one of a running turn can be answered.
    fn ask(&mut self, role: &str, id: &str, request: OwnedRequest, escalated: bool) -> Result<()> {
        if self.live(role).turn.is_none() { return Ok(()); }
        let (turn, what) = (self.turn_id(role), describe(&request));
        // In `auto` the agent's own check has asked for this one, so a yes counts once.
        let grants = if escalated || self.def.mode == Mode::Auto { Vec::new() } else { self.grants(&request) };
        let lasting = !grants.is_empty();
        let mut shown = request.clone();
        let mut add = |note: String| shown.agent_note = Some(match shown.agent_note.take() { Some(said) if !said.trim().is_empty() => format!("{said}\n{note}"), _ => note });
        // The names in the card can lead elsewhere, and a yes for the crew is for the real folder.
        if let OwnedKind::Edit(paths) = &request.kind {
            let named: Vec<PathBuf> = paths.iter().filter_map(|path| request.cwd.join(path).parent().map(Path::to_path_buf)).collect();
            let real: BTreeSet<String> = grants.iter().filter_map(|grant| match grant { Grant::Folder(folder) if !named.contains(folder) => Some(folder.display().to_string()), _ => None }).collect();
            if !real.is_empty() { add(format!("A yes for this {} is for files in {}.", self.def.whole(), real.into_iter().collect::<Vec<_>>().join(", "))); }
        }
        let card = self.show(role, turn, &what, &Card::Permission { what: what.clone(), request: shown, lasting, summary: None })?;
        if let OwnedKind::Command(line) = &request.kind { self.explain(card, line, &request.cwd)?; }
        if let Some(turn) = &mut self.live(role).turn { turn.requests.insert(id.into(), Open { request, escalated, card: Some(card), grants, told: None }); }
        Ok(())
    }

    /// Has the command of a card put into plain words. The card does not wait for it.
    fn explain(&mut self, card: i64, line: &str, cwd: &Path) -> Result<()> {
        let Some((explaining, think)) = explain::explain(&self.explain, card, &self.scrubber.redact(line).0, cwd) else { return Ok(()) };
        self.explaining.push(explaining);
        self.after_commit(move |_| { aside(think); Ok(()) })
    }

    /// Writes what the model has explained meanwhile to the cards that are still open.
    pub(super) fn take_summaries(&mut self) -> Result<bool> {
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
                // What Claude's own check gives back is for the user.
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
                    let open = turn.requests.entry(id).or_insert_with(|| Open { request, escalated: false, card: None, grants: Vec::new(), told: None });
                    open.told = Some(Told { answer, paths, waited: 0 });
                    Ok(())
                }
                (Ok(Decided::Answered), _) => this.has_yes(&role, &id, &request, paths, answer),
            })
        })
    }

    /// The agent has got the yes that waited for it.
    pub(super) fn delivered(&mut self, role: &str, id: &str) -> Result<()> {
        let open = self.live(role).turn.as_mut().and_then(|turn| turn.requests.get_mut(id));
        let Some((request, Told { answer, paths, .. })) = open.and_then(|open| Some((open.request.clone(), open.told.take()?))) else { return Ok(()) };
        self.has_yes(role, id, &request, paths, answer)
    }

    /// Writes what a yes means, once the agent has it.
    fn has_yes(&mut self, role: &str, id: &str, request: &OwnedRequest, paths: Vec<PathBuf>, answer: Option<Answer>) -> Result<()> {
        self.approved(role, id, request, paths)?;
        let lasting = answer.as_ref().is_some_and(|answer| answer.scope == Scope::Crew);
        if let Some(Answer { scope: Scope::Crew, grants, .. }) = &answer {
            // Each use of a stored one comes through `grants` too, so none counts where each edit is a question.
            let (agent, grants) = (self.agent(role), grants.clone());
            self.runtime.grants.entry(role.to_owned()).or_default().entry(agent).or_default().extend(grants);
        }
        let text = if lasting { format!("allowed until the {} ends", self.def.whole()) } else { "allowed once".into() };
        self.end_request(role, id, answer.as_ref(), &text, &Ok(()))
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
                    forbidden.push((role.clone(), id.clone(), reason, open.is_answered()));
                }
            }
        }
        for (role, id, reason, answered) in forbidden {
            if answered {
                self.after_commit(move |this| this.take_yes_back(&role, &id, reason))?;
            } else if let Some(open) = self.take_request(&role, &id) {
                self.withdraw_permission(&role, &id, &open, reason)?;
            }
        }
        Ok(())
    }

    /// Takes back a yes that the agent has not got yet. If it has, that counts, and `listen` comes to it.
    fn take_yes_back(&mut self, role: &str, id: &str, reason: &'static str) -> Result<()> {
        let told = self.decide(role, id, agents::Decision::Deny { reason: reason.into() });
        if told.is_err() {
            self.live(role).read_all();
            let has_it = |event: &DriverEvent| matches!(event, DriverEvent::Answered { id: given } if given == id);
            if self.taken_back(role, id) || self.live(role).events.iter().any(has_it) { return Ok(()); }
        }
        self.atomic(|this| {
            if let Err(error) = told { return this.not_told(role, id, None, &error); }
            let Some(open) = this.take_request(role, id) else { return Ok(()) };
            if let Some(turn) = &mut this.live(role).turn { turn.told.push(reason.into()); }
            this.refused_request(role, &describe(&open.request), policy_refusal(reason), &open.request)?;
            this.end_permission(&open, reason)
        })
    }

    /// A yes for the crew that is still on its way was meant for a mode that lets through more.
    pub(super) fn count_yes_once(&mut self) {
        let turns = self.roles.values_mut().filter_map(|live| live.turn.as_mut());
        for answer in turns.flat_map(|turn| turn.requests.values_mut()).filter_map(|open| open.told.as_mut()?.answer.as_mut()) { answer.scope = Scope::Once; }
    }

    fn withdraw_permission(&mut self, role: &str, id: &str, open: &Open, reason: &str) -> Result<()> {
        self.refuse(role, id, &open.request, reason, policy_refusal(reason))?;
        self.end_permission(open, reason)
    }

    fn end_permission(&self, open: &Open, reason: &str) -> Result<()> {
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
                if !yes { self.notice(&format!("The {} stopped after three rounds of jobs. The jobs that waited will not run.", self.def.whole()))?; }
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
    match reason {
        policy::NO_ROOT | policy::NO_WATCH => RefusedBy::Frag(reason.into()),
        _ if reason.contains("plan mode") => RefusedBy::Mode,
        _ => RefusedBy::Access,
    }
}
