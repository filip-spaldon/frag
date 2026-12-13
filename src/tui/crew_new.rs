use super::{app::{folder_path, nav, text_edit}, crew_picker::{self as picker, Picker}, crew_state::role_name, theme, ui};
use crate::cli::Ctx;
use crate::crew::{config::{CrewConfig, RoleConfig, Roles}, driver::{DriverSource, RealFactory, mock::Script}, model::{Approvals, Changes, Questions, Role, Routing}};
use crate::{live::{Live, State}, model::AgentKind};
use crate::settings::stored_model;
use crate::store::SessionRow;
use anyhow::{Context, Result, ensure};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, layout::Rect, style::Style, text::{Line, Span}, widgets::{Clear, Paragraph}};
use std::{path::{Path, PathBuf}, process::Command, sync::{Arc, OnceLock, mpsc::{self, Receiver, TryRecvError}}, time::{Duration, Instant}};

pub struct CrewNew {
    pub title: String,
    pub cwd: String,
    pub changes: Changes,
    pub approvals: Approvals,
    pub questions: Questions,
    pub routing: Routing,
    pub preset: String,
    pub roles: Roles,
    pub mock_script: Option<Script>,
    pub error: Option<String>,
    pub starting: bool,
    /// The older session this crew continues; its history is read when the crew starts.
    pub continues: Option<String>,
    from: Option<(String, Option<AgentKind>, String)>,
    /// Replaces disabled agents in the preset of a continued session.
    fallback: Option<RoleConfig>,
    track: String,
    presets: Vec<String>,
    field: usize,
    git: String,
    git_allowed: bool,
    /// Git mode is blocked only by uncommitted changes: a review-only crew starts in snapshots then.
    git_dirty: bool,
    git_wanted: Option<PathBuf>,
    git_job: Option<(u64, Receiver<FolderGit>)>,
    git_generation: u64,
    editing: Option<(Edit, String)>,
    picker: Option<(Role, Picker)>,
    scroll: i32,
    /// Short quotas for each agent, set by `App::tick` from the live service.
    pub(super) quotas: Vec<(AgentKind, String)>,
    /// A preset name the user was warned about; enter on the same name overwrites it.
    overwrite: Option<String>,
    /// The size check of the current folder: its generation, folder, snapshot file limit, and
    /// whether it is over the limit (set by a background thread when the check ends). At most one runs.
    size: Option<SizeCheck>,
    /// Bumped on every folder change: a check of an older generation is stale and ignored.
    generation: u64,
    /// The folder to check next and when: typing waits until the folder is unchanged for
    /// `SIZE_DEBOUNCE`, leaving the field checks at once.
    wanted: Option<(PathBuf, Instant)>,
    /// Size checks started (tests count them).
    scans: usize,
}

struct SizeCheck { generation: u64, folder: PathBuf, max: usize, big: Arc<OnceLock<bool>> }

/// How long the folder must stay unchanged while typing before its size is checked.
const SIZE_DEBOUNCE: Duration = Duration::from_millis(300);

#[derive(Clone, Copy)]
enum Edit { Preset, Bypass }

pub(super) enum Action { Keep, Cancel, Start, StartBypass, Save(String) }

fn git_output(path: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut git = Command::new("git");
    for (key, _) in std::env::vars_os().filter(|(key, _)| key.as_encoded_bytes().starts_with(b"GIT_")) {
        git.env_remove(key);
    }
    let output = git.current_dir(path).args(["-c", "core.fsmonitor=false"]).args(args).output().ok()?;
    output.status.success().then_some(output.stdout)
}

struct FolderGit {
    note: String,
    allowed: bool,
    dirty: bool,
}

impl FolderGit {
    fn read(path: &Path) -> Self {
        let unavailable = |note: &str| Self { note: note.into(), allowed: false, dirty: false };
        if !path.is_dir() { return unavailable("folder does not exist"); }
        let Some(root) = git_output(path, &["rev-parse", "--show-toplevel"]) else {
            return unavailable("not a git repo");
        };
        let branch = git_output(path, &["symbolic-ref", "--short", "HEAD"]);
        let root = String::from_utf8_lossy(&root);
        let root = Path::new(root.trim_end());
        let Some(status) = git_output(path, &["status", "--porcelain", "-z", "--untracked-files=all", "--ignore-submodules=none"]) else {
            return unavailable("git status unavailable");
        };
        let clean = !crate::crew::changes::dirty_status(root, &status);
        let root_selected = path.canonicalize().ok().as_deref() == Some(root);
        let committed = git_output(path, &["rev-parse", "--verify", "HEAD"]).is_some();
        let eligible = root_selected && branch.is_some() && committed;
        Self { allowed: eligible && clean, dirty: eligible && !clean,
            note: format!("git repo · {} · {}{}", branch.as_ref().map_or_else(|| "detached".into(), |branch| String::from_utf8_lossy(branch).trim_end().to_owned()),
                if clean { "clean" } else { "dirty" }, if root_selected { "" } else { " · choose repo root for git mode" }) }
    }
}

impl CrewNew {
    pub fn new(ctx: &Ctx, cwd: &str) -> Result<Self> {
        let cfg = &ctx.cfg.crew;
        let mut presets: Vec<String> = ["default", "cheap", "review-only"].map(str::to_owned).into();
        presets.extend(cfg.presets.keys().filter(|name| !matches!(name.as_str(), "default" | "cheap" | "review-only")).cloned());
        let mut form = Self {
            title: String::new(), cwd: cwd.into(), changes: cfg.changes, approvals: cfg.approvals,
            questions: cfg.questions, routing: Routing::default(), preset: "default".into(), roles: cfg.preset("default")?,
            mock_script: std::env::var_os("FRAG_CREW_MOCK_SCRIPT").map(|path| crate::crew::cli::script(Path::new(&path))).transpose()?,
            error: None, starting: false, continues: None, from: None, fallback: None, track: String::new(), presets, field: 0, git: String::new(),
            git_allowed: false, git_dirty: false, git_wanted: None, git_job: None, git_generation: 0, editing: None, picker: None, scroll: 0, quotas: Vec::new(), overwrite: None, size: None,
            generation: 0, wanted: None, scans: 0,
        };
        form.refresh_folder(ctx);
        Ok(form)
    }

    /// The dialog for a crew that continues `session`, on the Coordinator row: the folder and
    /// title are known, the roles are what is left to choose.
    pub fn continuing(ctx: &Ctx, session: &SessionRow) -> Result<Self> {
        let agent = session.chain.iter().rev().copied().chain(AgentKind::ALL)
            .find(|&agent| ctx.cfg.agent_enabled(agent)).context("set up an agent to continue a session")?;
        let mut fallback = agent_defaults(ctx, agent);
        let builtins = CrewConfig::default().preset("default")?;
        let builtin = builtins.values().flatten().find(|spec| spec.agent == agent)
            .context("no crew defaults for the configured agent")?;
        if fallback.model.is_empty() { fallback.model.clone_from(&builtin.model); }
        if fallback.effort.is_empty() { fallback.effort.clone_from(&builtin.effort); }
        let cwd = crate::cli::home_rel(&ctx.paths, &session.cwd);
        let mut form = Self::new(ctx, &cwd)?;
        form.title = format!("Continue: {}", session.title);
        form.continues = Some(session.id.clone());
        let segments = ctx.store.session_segments(&session.id)?;
        let prompts = session.turns;
        let native = segments.last();
        form.from = Some((session.title.clone(), native.map(|segment| segment.agent),
            format!("{prompts} {}{}", if prompts == 1 { "prompt" } else { "prompts" },
                native.map_or_else(String::new, |segment| format!(" · native session {}", crate::cli::short(&segment.native_id))))));
        form.fallback = Some(fallback);
        form.roles = form.preset_roles(ctx, "default")?;
        form.field = form.fields().iter().position(|field| *field == Field::Role(Role::Coordinator)).unwrap_or(0);
        Ok(form)
    }

    /// Roles that got Agy's saved model label before its models were known get the id.
    pub(super) fn resolve_agy_label(&mut self, models: &[crate::live::ModelInfo]) {
        for spec in self.roles.values_mut().flatten().chain(&mut self.fallback).filter(|spec| spec.agent == AgentKind::Agy) {
            if let Some((id, effort)) = crate::adapters::agy::catalog::resolve_label(models, &spec.model) {
                spec.model = id;
                if let Some(effort) = effort { spec.effort = effort; }
            }
        }
    }

    fn preset_roles(&self, ctx: &Ctx, name: &str) -> Result<Roles> {
        let mut roles = ctx.cfg.crew.preset(name)?;
        if let Some(fallback) = &self.fallback {
            for spec in roles.values_mut().flatten().filter(|spec| !ctx.cfg.agent_enabled(spec.agent)) {
                spec.agent = fallback.agent;
                spec.model.clone_from(&fallback.model);
                spec.effort.clone_from(&fallback.effort);
            }
        }
        Ok(roles)
    }

    pub fn source(&self) -> DriverSource {
        self.mock_script.as_ref().map_or_else(|| DriverSource::Real(Box::new(RealFactory)), |script| DriverSource::Mock(script.clone()))
    }

    fn invalidate_git(&mut self, note: &str) {
        self.git_generation += 1;
        self.git_wanted = None;
        self.git_allowed = false;
        self.git_dirty = false;
        self.git = note.into();
    }

    fn refresh_folder(&mut self, ctx: &Ctx) {
        self.want_size(ctx, Instant::now());
        self.invalidate_git("reading…");
        self.git_wanted = folder_path(&ctx.paths.home, &self.cwd);
        if self.git_wanted.is_none() { self.git.clear(); }
        self.poll_git();
    }

    fn poll_git(&mut self) {
        if let Some((generation, receiver)) = &self.git_job {
            match receiver.try_recv() {
                Err(TryRecvError::Empty) => return,
                Ok(result) if *generation == self.git_generation => {
                    self.git = result.note;
                    self.git_allowed = result.allowed;
                    self.git_dirty = result.dirty;
                }
                Err(TryRecvError::Disconnected) if *generation == self.git_generation =>
                    self.git = "git status unavailable".into(),
                _ => {}
            }
            self.git_job = None;
        }
        let Some(path) = self.git_wanted.take() else { return };
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || { let _ = sender.send(FolderGit::read(&path)); });
        self.git_job = Some((self.git_generation, receiver));
    }

    /// Asks for a size check of the folder in the field, from `at` on. Listing a big folder takes a
    /// while: the dialog stays usable and says it when it is known.
    fn want_size(&mut self, ctx: &Ctx, at: Instant) {
        let path = folder_path(&ctx.paths.home, &self.cwd).filter(|path| path.is_dir());
        let current = self.size.as_ref().filter(|check| check.generation == self.generation);
        if path.is_some() && current.is_some_and(|check| Some(&check.folder) == path.as_ref()) && self.wanted.is_none() { return; }
        self.generation += 1;
        self.wanted = path.map(|path| (path, at));
        self.poll_size(ctx);
    }

    /// Starts the wanted size check once it is due and no other check runs.
    pub fn poll_size(&mut self, ctx: &Ctx) {
        self.poll_git();
        let running = self.size.as_ref().is_some_and(|check| check.big.get().is_none());
        if running || self.wanted.as_ref().is_none_or(|(_, at)| Instant::now() < *at) { return; }
        let Some((folder, _)) = self.wanted.take() else { return };
        let (max_files, max_bytes) = (ctx.cfg.crew.snapshot_max_files, ctx.cfg.crew.snapshot_max_file_mb * 1024 * 1024);
        let big = Arc::new(OnceLock::new());
        let (path, result) = (folder.clone(), big.clone());
        std::thread::spawn(move || {
            let _ = result.set(crate::crew::changes::too_many_files(&path, max_files, max_bytes).unwrap_or(false));
        });
        self.scans += 1;
        self.size = Some(SizeCheck { generation: self.generation, folder, max: max_files, big });
    }

    /// A size check is wanted or running: the dialog redraws until it ends.
    pub fn size_busy(&self) -> bool {
        self.git_wanted.is_some() || self.git_job.is_some() || self.wanted.is_some() || self.size.as_ref().is_some_and(|check| check.big.get().is_none())
    }

    /// The snapshot file limit when the current folder is known to be over it.
    fn big_folder(&self) -> Option<usize> {
        self.size.as_ref().filter(|check| check.generation == self.generation && check.big.get() == Some(&true)).map(|check| check.max)
    }

    #[cfg(test)]
    pub(super) fn size_state(&self) -> (usize, Option<usize>) { (self.scans, self.big_folder()) }

    pub fn folder(&mut self, ctx: &Ctx) -> Result<PathBuf> {
        self.poll_git();
        let folder = folder_path(&ctx.paths.home, &self.cwd).context("enter a folder")?;
        ensure!(folder.is_dir(), "folder does not exist");
        ensure!(self.changes != Changes::Git || self.git_ok(), "git mode requires a clean repository root on a branch with a commit");
        Ok(folder)
    }

    /// Git mode can be chosen: a clean repository root, or a dirty one for a review-only crew
    /// (which then starts in snapshots).
    fn git_ok(&self) -> bool { self.git_allowed || (self.git_dirty && self.preset == "review-only") }

    /// Why git mode cannot start in the current folder (shown on the Changes row and on enter).
    fn git_blocked(&self) -> &'static str {
        if self.git == "reading…" { "reading folder status…" }
        else if self.git_dirty { "git needs a clean tree: commit/stash or pick snapshots" }
        else { "git needs a clean repository root on a branch with a commit" }
    }

    fn review_snapshots(&self) -> bool { !self.git_allowed && self.git_dirty && self.preset == "review-only" }

    pub fn extra(&self, ctx: &Ctx, folder: &Path) -> Vec<PathBuf> {
        if self.changes != Changes::Snapshots { return Vec::new(); }
        self.track.split(',').map(str::trim).filter(|path| !path.is_empty()).filter_map(|path| {
            if path.starts_with('~') { folder_path(&ctx.paths.home, path) } else { Some(folder.join(path)) }
        }).collect()
    }

    pub fn saved(&mut self, name: String) {
        if !self.presets.contains(&name) { self.presets.push(name.clone()); }
        self.preset = name;
    }

    pub(super) fn key(&mut self, ctx: &Ctx, live: &mut Live, key: KeyEvent) -> Result<Action> {
        self.error = None;
        self.poll_git();
        if let Some((role, open)) = &mut self.picker {
            match open.key(key, picker::Data { catalog: live.models(open.agent()),
                agents: &ctx.cfg.enabled_agents(), quotas: &self.quotas, hints: &[] }) {
                picker::Action::Keep => {}
                picker::Action::Retry(agent) => live.retry_models(agent),
                picker::Action::Cancel => self.picker = None,
                picker::Action::Apply(choice) => {
                    let spec = self.roles.get_mut(role).and_then(Option::as_mut).expect("picker has an active role");
                    match choice {
                        picker::Choice::Agent(agent) => change_agent(spec, agent),
                        picker::Choice::Model { id, effort } => { spec.model = id; spec.effort = effort; }
                        picker::Choice::Effort(effort) => spec.effort = effort,
                    }
                    self.picker = None;
                }
            }
            return Ok(Action::Keep);
        }
        if let Some((edit, mut value)) = self.editing.take() {
            match key.code {
                KeyCode::Esc => {}
                KeyCode::Enter => match edit {
                    Edit::Preset if ctx.cfg.crew.presets.contains_key(&value) && self.overwrite.as_deref() != Some(&value) => {
                        self.overwrite = Some(value.clone());
                        self.editing = Some((edit, value.clone()));
                        anyhow::bail!("preset {value} exists: press enter again to overwrite it");
                    }
                    Edit::Preset => return Ok(Action::Save(value)),
                    Edit::Bypass if value == "bypass" => return Ok(Action::StartBypass),
                    Edit::Bypass => {
                        self.editing = Some((edit, value));
                        anyhow::bail!("type bypass to confirm");
                    }

                },
                _ => {
                    text_edit(&mut value, key);
                    self.editing = Some((edit, value));
                }
            }
            return Ok(Action::Keep);
        }
        let fields = self.fields();
        let field = fields[self.field.min(fields.len() - 1)];
        match key.code {
            KeyCode::Esc => return Ok(Action::Cancel),
            KeyCode::Enter if self.changes == Changes::Git && self.git == "checking on field exit" => {
                self.refresh_folder(ctx);
            }
            KeyCode::Enter if self.changes == Changes::Git && !self.git_ok() =>
                anyhow::bail!("{}", self.git_blocked()),
            KeyCode::Enter if self.approvals == Approvals::Bypass => self.editing = Some((Edit::Bypass, String::new())),
            KeyCode::Enter => return Ok(Action::Start),
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.overwrite = None;
                self.editing = Some((Edit::Preset, String::new()));
            }
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(3),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(3),
            _ if nav(&mut self.field, fields.len(), key) => {
                self.scroll = 0;
                if field == Field::Folder { self.refresh_folder(ctx); }
            }
            _ => match field {
                Field::Title => { text_edit(&mut self.title, key); }
                Field::Folder => {
                    if text_edit(&mut self.cwd, key) {
                        self.want_size(ctx, Instant::now() + SIZE_DEBOUNCE);
                        self.invalidate_git("checking on field exit");
                    }
                }
                Field::Track => { text_edit(&mut self.track, key); }
                Field::Changes if horizontal(key) => {
                    let modes = if self.git_ok() { &[Changes::Snapshots, Changes::Git, Changes::Off][..] }
                        else { &[Changes::Snapshots, Changes::Off][..] };
                    self.changes = cycle(modes, &self.changes, key);
                }
                Field::Approvals if horizontal(key) =>
                    self.approvals = cycle(&[Approvals::Auto, Approvals::Bypass, Approvals::Ask], &self.approvals, key),
                Field::Questions if horizontal(key) =>
                    self.questions = cycle(&[Questions::Ask, Questions::Assume], &self.questions, key),
                Field::Routing if horizontal(key) =>
                    self.routing = cycle(&[Routing::Auto, Routing::Fixed], &self.routing, key),
                Field::Preset if horizontal(key) => {
                    self.preset = cycle(&self.presets, &self.preset, key);
                    self.roles = self.preset_roles(ctx, &self.preset)?;
                }
                Field::Role(role) => self.role_key(ctx, role, key)?,
                _ => {}
            }
        }
        Ok(Action::Keep)
    }

    fn role_key(&mut self, ctx: &Ctx, role: Role, key: KeyEvent) -> Result<()> {
        if key.code == KeyCode::Char('o') && !role.required() {
            let spec = self.roles.get(&role).and_then(Option::as_ref).is_none()
                .then(|| self.preset_roles(ctx, "default")).transpose()?.and_then(|roles| roles[&role].clone());
            self.roles.insert(role, spec);
        }
        let Some(spec) = self.roles.get_mut(&role).and_then(Option::as_mut) else { return Ok(()); };
        let kind = match key.code {
            KeyCode::Left | KeyCode::Right => {
                let agents = ctx.cfg.enabled_agents();
                if !agents.is_empty() { change_agent(spec, cycle(&agents, &spec.agent, key)); }
                return Ok(());
            }
            KeyCode::Char('a') => picker::Kind::Agent,
            KeyCode::Char('m') => picker::Kind::Model,
            KeyCode::Char('e') => picker::Kind::Effort,
            _ => return Ok(()),
        };
        ensure!(matches!(kind, picker::Kind::Agent) || ctx.cfg.agent_enabled(spec.agent),
            "{} is disabled; choose an enabled agent with a", spec.agent.name());
        self.picker = Some((role, Picker::new(kind, role_name(role), spec.agent, &spec.model, &spec.effort)));
        Ok(())
    }

    fn fields(&self) -> Vec<Field> {
        let mut fields = Vec::new();
        if self.from.is_none() { fields.push(Field::Title); }
        fields.extend([Field::Folder, Field::Changes]);
        if self.changes == Changes::Snapshots { fields.push(Field::Track); }
        fields.extend([Field::Approvals, Field::Questions, Field::Routing, Field::Preset]);
        fields.extend(Role::ALL.map(Field::Role));
        fields
    }

    pub(super) fn roles_for_start(&self, ctx: &Ctx, live: &Live) -> Result<Roles> {
        let mut roles = self.roles.clone();
        for (role, spec) in &mut roles {
            let Some(spec) = spec else { continue };
            if !ctx.cfg.agent_enabled(spec.agent) { continue; }
            match live.models(spec.agent) {
                State::Loading => anyhow::bail!("{}: asking {} for models…", role_name(*role), spec.agent.name()),
                State::Unavailable(_) => {}
                State::Ready(models, _) => {
                    let model = picker::find_model(models, &spec.model).with_context(|| format!(
                        "{}: {} not offered by {}; choose a model with m",
                        role_name(*role), stored_model(&spec.model), spec.agent.name()))?;
                    spec.effort = picker::valid_effort(model, &spec.effort).into();
                    if spec.model.is_empty() { spec.model.clone_from(&model.id); }
                }
            }
        }
        Ok(roles)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field { Title, Folder, Changes, Track, Approvals, Questions, Routing, Preset, Role(Role) }

pub(super) fn agent_defaults(ctx: &Ctx, agent: AgentKind) -> RoleConfig {
    let config = ctx.cfg.agent(agent);
    RoleConfig { agent, model: config.default_model.clone(), effort: config.default_effort.clone(), subagents: Vec::new() }
}

fn horizontal(key: KeyEvent) -> bool { matches!(key.code, KeyCode::Left | KeyCode::Right) }

fn cycle<T: Clone + PartialEq>(choices: &[T], value: &T, key: KeyEvent) -> T {
    // A value that is not offered (git on a dirty tree) moves to the first choice.
    let Some(index) = choices.iter().position(|choice| choice == value) else { return choices[0].clone() };
    let offset = if key.code == KeyCode::Left { choices.len() - 1 } else { 1 };
    choices[(index + offset) % choices.len()].clone()
}

fn change_agent(spec: &mut RoleConfig, agent: AgentKind) {
    if spec.agent != agent {
        *spec = RoleConfig { agent, model: String::new(), effort: String::new(), subagents: Vec::new() };
    }
}

fn columns(text: &str, width: usize) -> String {
    let text = ui::head_fit(text, width);
    let used = Line::raw(&text).width();
    format!("{text}{}", " ".repeat(width.saturating_sub(used)))
}

fn labeled(label: &str, focused: bool, value: Vec<Span<'static>>) -> Line<'static> {
    let mut spans = vec![Span::styled(columns(label, 12), if focused { theme::key() } else { theme::dim() })];
    spans.extend(value);
    Line::from(spans)
}

fn radio(name: &str, selected: bool, available: bool) -> Vec<Span<'static>> {
    if !available {
        return vec![Span::styled(format!("{} {name}", if selected { "(•)" } else { "( )" }), theme::dim())];
    }
    vec![Span::styled(if selected { "(•) " } else { "( ) " }, if selected { theme::key() } else { theme::dim() }),
        Span::styled(name.to_owned(), if selected { theme::bold() } else { theme::plain() })]
}

fn right_hint(mut line: Line<'static>, hint: Line<'static>, width: usize) -> Line<'static> {
    if let Some(gap) = width.checked_sub(line.width() + hint.width()).filter(|gap| *gap >= 2) {
        line.spans.push(Span::raw(" ".repeat(gap)));
        line.spans.extend(hint.spans);
    }
    line
}

fn note_rows(line: Line<'static>, note: &str, style: Style, width: usize) -> Vec<Line<'static>> {
    if line.width() + 2 + Line::raw(note).width() <= width {
        let mut line = line;
        line.spans.push(Span::styled(format!("  {note}"), style));
        return vec![line];
    }
    let indent = 12.min(width / 3);
    std::iter::once(line).chain(ui::wrap_line(&Line::styled(note.to_owned(), style), width - indent)
        .into_iter().map(|mut line| {
            line.spans.insert(0, Span::raw(" ".repeat(indent)));
            line
        })).collect()
}

fn preset_line(form: &CrewNew, focused: bool, width: usize) -> Line<'static> {
    let hint = picker::keys(&[("ctrl+s", "Save as preset")]);
    let room = width.saturating_sub(12);
    let shown = if room >= hint.width() + 24 { room - hint.width() - 3 } else { room };
    let selected = form.presets.iter().position(|name| *name == form.preset).unwrap_or(0);
    let size = |name: &str| Line::raw(name).width() + 3;
    let mut start = selected;
    let mut used = size(&form.presets[selected]);
    while start > 0 && used + size(&form.presets[start - 1]) <= shown {
        start -= 1;
        used += size(&form.presets[start]);
    }
    let mut spans = Vec::new();
    let mut remaining = shown;
    for (index, name) in form.presets.iter().enumerate().skip(start) {
        if index != selected && size(name) > remaining { break; }
        let title = ui::head_fit(name, remaining.saturating_sub(2));
        spans.push(Span::styled(format!(" {title} "), if index == selected { theme::pill() } else { theme::plain() }));
        spans.push(Span::raw(" "));
        remaining = remaining.saturating_sub(size(name));
    }
    right_hint(labeled("Preset", focused, spans), hint, width)
}

fn role_model(spec: &RoleConfig, live: &Live) -> (String, String, Style) {
    let (model, effort, style) = picker::shown_model(live.models(spec.agent), &spec.model, &spec.effort);
    (if model.is_empty() { stored_model("").into() } else { model }, effort, style)
}

/// Cells of the Model column: the longest name of all roles, so the columns stay aligned.
fn model_column(form: &CrewNew, live: &Live) -> usize {
    form.roles.values().flatten().map(|spec| Line::raw(role_model(spec, live).0).width() + 1).fold(20, usize::max)
}

fn role_rows(form: &CrewNew, role: Role, focused: bool, live: &Live, width: usize) -> Vec<Line<'static>> {
    let mut spans = vec![Span::styled(if focused { "▌ " } else { "  " }, theme::key()),
        Span::raw(columns(role_name(role), 14))];
    let Some(spec) = form.roles.get(&role).and_then(Option::as_ref) else {
        spans.push(Span::styled("off", theme::dim()));
        return vec![Line::from(spans)];
    };
    let (model, effort, style) = role_model(spec, live);
    let effort = effort.as_str();
    spans.push(Span::styled(columns(spec.agent.name(), 9), theme::agent(spec.agent).patch(theme::bold())));
    let quota = picker::quota_spans(spec.agent, &form.quotas);
    let model_width = model_column(form, live);
    let effort_width = 9;
    let quota_width = quota.iter().map(Span::width).sum::<usize>().max(14);
    if width >= 70.max(25 + model_width + effort_width + quota_width) {
        spans.push(Span::styled(columns(&model, model_width), style));
        spans.push(Span::styled(columns(effort, effort_width), theme::effort(effort)));
        spans.extend(quota);
        return vec![Line::from(spans)];
    }
    spans.extend(quota);
    let mut detail = vec![Span::raw("    "), Span::styled(model, style)];
    if !effort.is_empty() {
        detail.push(Span::raw(" · "));
        detail.push(Span::styled(effort.to_owned(), theme::effort(effort)));
    }
    let mut lines = vec![Line::from(spans)];
    lines.extend(ui::wrap_line(&Line::from(detail), width));
    lines
}

fn field_rows(form: &CrewNew, field: Field, focused: bool, live: &Live, width: usize) -> Vec<Line<'static>> {
    let field_line = |label, spans| labeled(label, focused, spans);
    let text = |value: &str| vec![Span::raw(value.to_owned())];
    match field {
        Field::Title if form.from.is_some() => {
            let (title, agent, info) = form.from.as_ref().unwrap();
            let mut source = theme::agents(&agent.iter().copied().collect::<Vec<_>>());
            if !source.is_empty() { source.push(Span::raw(" · ")); }
            source.push(Span::raw(info.clone()));
            vec![field_line("From", text(title)), labeled("", false, source)]
        }
        Field::Title => vec![field_line("Title", text(&ui::tail_fit(&form.title, width.saturating_sub(12))))],
        Field::Folder => {
            let mut note = if form.git_allowed { format!("✓ {}", form.git) } else { form.git.clone() };
            if let Some(max) = form.big_folder() { note.push_str(&format!(" · >{} files", file_count(max))); }
            let style = if form.git_allowed { theme::ok() } else { theme::warn() };
            let room = width.saturating_sub(12);
            let folder = if Line::raw(&note).width() + 9 < room {
                ui::tail_fit(&form.cwd, room - Line::raw(&note).width() - 2)
            } else { ui::tail_fit(&form.cwd, room) };
            note_rows(field_line("Folder", text(&folder)), &note, style, width)
        }
        Field::Changes => {
            let snapshot_note = form.big_folder().map_or_else(
                || "private snapshots of folder + extra paths; undo per task and file".into(),
                |max| format!("big folder (>{} files): tracks edited files only", file_count(max)));
            let git_note = if form.review_snapshots() { "dirty tree: review-only uses snapshots" }
                else if form.git == "not a git repo" { "not a git repo" }
                else if !form.git_ok() { form.git_blocked() }
                else { "branch frag/<slug> from HEAD, one commit per accepted task" };
            [(Changes::Snapshots, snapshot_note.as_str(), true),
                (Changes::Git, git_note, form.git_ok()),
                (Changes::Off, "no tracking; the Diff tab lists edited files", true)]
                .into_iter().flat_map(|(mode, note, available)| {
                    let mut spans = radio(&mode.to_string(), form.changes == mode, available);
                    spans.push(Span::raw(" ".repeat(13 - spans.iter().map(Span::width).sum::<usize>())));
                    spans.push(Span::styled(format!("  {note}"), theme::dim()));
                    ui::wrap_line(&field_line(if mode == Changes::Snapshots { "Changes" } else { "" }, spans), width)
                }).collect()
        }
        Field::Track => {
            let available = form.changes == Changes::Snapshots;
            let path = ui::tail_fit(&form.track, width.saturating_sub(12));
            let value = if available { text(&path) } else { vec![Span::styled(path, theme::dim())] };
            let line = field_line("Track also", value);
            let note = if !available { "available with snapshots" }
                else if form.from.is_none() { "outside the repo; files agents edit elsewhere are added too" } else { "" };
            if note.is_empty() || line.width() + 2 + Line::raw(note).width() > width { vec![line] }
            else { note_rows(line, note, theme::dim(), width) }
        }
        Field::Approvals | Field::Questions | Field::Routing => {
            let (label, choices): (_, Vec<(&str, bool)>) = if field == Field::Approvals {
                ("Approvals", vec![("auto", form.approvals == Approvals::Auto),
                    ("bypass", form.approvals == Approvals::Bypass), ("ask", form.approvals == Approvals::Ask)])
            } else if field == Field::Routing {
                ("Routing", vec![("auto by difficulty", form.routing == Routing::Auto), ("fixed roles", form.routing == Routing::Fixed)])
            } else {
                ("Questions", vec![("ask when unclear", form.questions == Questions::Ask),
                    ("assume and list the assumptions", form.questions == Questions::Assume)])
            };
            let mut spans = Vec::new();
            for (name, selected) in choices {
                if !spans.is_empty() { spans.push(Span::raw("   ")); }
                spans.extend(radio(name, selected, true));
            }
            let line = field_line(label, spans);
            if line.width() > width { return ui::wrap_line(&line, width); }
            vec![match field {
                Field::Approvals => right_hint(line, Line::styled("/approvals changes it later", theme::dim()), width),
                Field::Routing => right_hint(line, Line::styled("/routing changes it later", theme::dim()), width),
                _ => line,
            }]
        }
        Field::Preset => vec![preset_line(form, focused, width)],
        Field::Role(role) => role_rows(form, role, focused, live, width),
    }
}

fn file_count(count: usize) -> String {
    if count.is_multiple_of(1000) { format!("{}k", count / 1000) } else { count.to_string() }
}

pub(super) fn draw(frame: &mut Frame, form: &CrewNew, ctx: &Ctx, live: &Live) {
    let area = frame.area();
    let wide = area.height >= 25;
    let title = if form.from.is_some() { "Continue as crew" } else { "New session" };
    let width = area.width.min(102);
    let height = area.height.min(26);
    let rect = Rect::new(area.x + (area.width - width) / 2, area.y + (area.height - height) / 3, width, height);
    let block = ui::pane(title, true);
    let inner = block.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);
    if inner.is_empty() { return; }
    if form.starting {
        let buf = frame.buffer_mut();
        buf.set_stringn(inner.x, inner.y, "starting…", inner.width.into(), theme::accent());
        if inner.height > 1 {
            buf.set_line(inner.x, inner.bottom() - 1, &picker::keys(&[("esc", "Close")]), inner.width);
        }
        return;
    }
    let width = usize::from(inner.width);
    let fields = form.fields();
    let focus = fields[form.field.min(fields.len() - 1)];
    let mut lines = Vec::new();
    let mut focused = 0..1;
    if wide { lines.push(Line::default()); }
    for field in [Field::Title, Field::Folder, Field::Changes, Field::Track, Field::Approvals, Field::Questions, Field::Routing, Field::Preset]
        .into_iter().chain(Role::ALL.map(Field::Role)) {
        if wide && matches!(field, Field::Changes | Field::Role(Role::Coordinator)) { lines.push(Line::default()); }
        if field == Field::Role(Role::Coordinator) {
            let model = model_column(form, live);
            let quota = if picker::shows_blocking_window(&form.quotas) { "Live quota" } else { "5h quota" };
            let header = if width >= 70.max(25 + model + 9 + 14) {
                format!("  Role          Agent    {}Effort   {quota}", columns("Model", model))
            } else { format!("  Role          Agent    {quota}") };
            lines.push(Line::styled(header, theme::bold()));
            lines.push(Line::styled(format!("   {}", "─".repeat(width.saturating_sub(3))), theme::line()));
        }
        let start = lines.len();
        lines.extend(field_rows(form, field, focus == field && fields.contains(&field), live, width));
        if field == focus { focused = start..lines.len(); }
    }
    let note = if form.from.is_some() {
        "The crew starts with the history of this session from frag; the native session stays as it is."
    } else { "Coordinator and Executor are required; Planner, Tester and Reviewer can be off." };
    lines.extend(ui::wrap_line(&Line::styled(format!("  {note}"), theme::dim()), width));
    let mut status = Vec::new();
    if let Some((edit, value)) = &form.editing {
        let (label, apply) = match edit {
            Edit::Preset => ("Save roles as preset", "Save"),
            Edit::Bypass => ("Bypass skips write approvals. Type bypass to confirm", "Confirm"),
        };
        let mut spans = vec![Span::styled(label, theme::warn().patch(theme::bold())),
            Span::raw(format!(" › {value}▏   "))];
        spans.extend(picker::keys(&[("enter", apply), ("esc", "Cancel")]).spans);
        status.extend(ui::wrap_line(&Line::from(spans), width));
    }
    if let Some(error) = &form.error { status.extend(ui::wrap_line(&Line::styled(error.clone(), theme::warn()), width)); }
    let start = if form.from.is_some() { "Continue" } else { "Start" };
    let mut keys = vec![("enter", start)];
    if let Field::Role(role) = focus {
        if form.roles.get(&role).is_some_and(Option::is_some) { keys.extend([("a", "Agent"), ("m", "Model"), ("e", "Effort")]); }
        if !role.required() { keys.push(("o", "On/off")); }
        if width >= 80 { keys.extend([("tab", "Next"), ("ctrl+s", "Save preset")]); }
        keys.push(("esc", "Cancel"));
    } else if width < 65 {
        keys.extend([("tab", "Field"), ("←→", "Set"), ("^s", "Save"), ("esc", "Back")]);
    } else {
        keys.extend([("tab", "Next field"), ("←→", "Change"), ("ctrl+s", "Save preset"), ("esc", "Cancel")]);
    }
    let footer = picker::key_line(&keys, if width < 65 { " " } else { "   " });
    let mut footer = ui::wrap_line(&footer, width);
    footer.truncate(usize::from(inner.height.saturating_sub(1).max(1)));
    let footer_rows = footer.len() as u16;
    let status_rows = status.len().min(usize::from(inner.height.saturating_sub(footer_rows + 1)));
    let body_rows = usize::from(inner.height - footer_rows) - status_rows;
    if lines.len() > body_rows && footer.len() == 1 {
        footer[0] = right_hint(footer[0].clone(), picker::keys(&[("Pg↑↓", "Scroll")]), width);
    }
    let first = focused.end.saturating_sub(body_rows).min(focused.start);
    let first = first.saturating_add_signed(form.scroll as isize).min(lines.len().saturating_sub(body_rows));
    frame.render_widget(Paragraph::new(lines.into_iter().skip(first).take(body_rows).collect::<Vec<_>>()),
        Rect { height: body_rows as u16, ..inner });
    let y = inner.bottom() - footer_rows;
    frame.render_widget(Paragraph::new(status.into_iter().take(status_rows).collect::<Vec<_>>()),
        Rect { y: y - status_rows as u16, height: status_rows as u16, ..inner });
    frame.render_widget(Paragraph::new(footer), Rect { y, height: footer_rows, ..inner });

    if let Some((_, open)) = &form.picker {
        frame.buffer_mut().set_style(rect, theme::dim());
        open.draw(frame, area, picker::Data { catalog: live.models(open.agent()),
            agents: &ctx.cfg.enabled_agents(), quotas: &form.quotas, hints: &[] });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::{Config, Paths}, store::Store};

    #[test]
    fn folder_probe_drops_a_completed_read_for_the_previous_folder() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ctx = Ctx { paths: Paths::with_home(dir.path()), store: Store::open_in_memory()?, cfg: Config::default() };
        let mut form = CrewNew::new(&ctx, "")?;
        form.cwd = "~".into();
        let (sender, receiver) = mpsc::channel();
        form.git_job = Some((form.git_generation, receiver));
        form.refresh_folder(&ctx);
        assert_eq!(form.git, "reading…");
        assert!(!form.git_ok());
        sender.send(FolderGit { note: "old repo".into(), allowed: true, dirty: false })?;
        form.poll_git();
        assert_eq!(form.git, "reading…");
        assert!(!form.git_ok());
        Ok(())
    }
}
