use super::mouse::{self, Target};
use super::{app::{folder_path, nav}, crew_input::{self, Input}, path_search::{self, Job, Search, Source}, crew_picker::{self as picker, Picker}, crew_state::role_name, theme, ui};
use crate::cli::Ctx;
use crate::crew::{config::{CrewConfig, RoleConfig, Roles}, driver::{DriverSource, RealFactory, mock::Script}, model::{Approvals, Changes, Questions, Role, Routing}};
use crate::{live::{Live, State}, model::AgentKind};
use crate::settings::stored_model;
use crate::store::{SessionFilter, SessionRow};
use anyhow::{Context, Result, ensure};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, layout::Rect, style::Style, text::{Line, Span}, widgets::{Clear, Paragraph}};
use std::{path::{Path, PathBuf}, sync::{Arc, OnceLock, atomic::AtomicBool, mpsc::TryRecvError}, time::{Duration, Instant}};

pub struct CrewNew {
    pub title: Input,
    pub cwd: Input,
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
    track: Input,
    presets: Vec<String>,
    field: usize,
    git: String,
    git_reason: &'static str,
    changes_manual: bool,
    git_wanted: Option<(PathBuf, Instant)>,
    git_job: Option<Job<FolderGit>>,
    editing: Option<(Edit, Input)>,
    recent: Option<Vec<PathBuf>>,
    paths: Option<Search>,
    path_choice: Option<usize>,
    picker: Option<(Role, Picker)>,
    scroll: i32,
    /// The quota of each agent, set by `App::tick` from the live service.
    pub(super) quotas: super::crew_quota::Quotas,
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

struct FolderGit {
    note: String,
    reason: &'static str,
}

impl FolderGit {
    fn read(path: &Path, home: &Path, cancelled: &AtomicBool) -> Self {
        let unavailable = |reason: &'static str| Self { note: reason.into(), reason };
        let Ok(path) = path.canonicalize() else { return unavailable("folder does not exist") };
        if !path.is_dir() { return unavailable("folder does not exist"); }
        if path == home || home.canonicalize().is_ok_and(|home| path == home) {
            return unavailable("home folder · git status skipped");
        }
        let until = Instant::now() + Duration::from_secs(3);
        let output = |args: &[&str]| path_search::git_output(&path, args, until, cancelled);
        let git = |args: &[&str]| {
            let out = output(args).ok()?;
            out.status.success().then_some(out.stdout)
        };
        let root = match output(&["rev-parse", "--show-toplevel"]) {
            Ok(out) if out.status.success() => out.stdout,
            Ok(_) => return unavailable("not a git repo"),
            Err(_) => return unavailable("git status unavailable"),
        };
        let branch = git(&["symbolic-ref", "--short", "HEAD"]);
        let root = String::from_utf8_lossy(&root);
        let root = Path::new(root.trim_end());
        let branch_name = branch.as_ref().map_or_else(|| "detached".into(), |branch| String::from_utf8_lossy(branch).trim_end().to_owned());
        let result = |detail: &str, reason| Self { note: format!("git repo · {branch_name} · {detail}"), reason };
        if path != root { return result("choose repo root for git mode", "git needs the repository root"); }
        if branch.is_none() { return result("needs a branch", "detached HEAD · git needs a branch"); }
        if git(&["rev-parse", "--verify", "HEAD"]).is_none() {
            return result("no commit", "git needs a commit");
        }
        let Some(status) = git(&["status", "--porcelain", "-z", "--untracked-files=all", "--ignore-submodules=none"]) else {
            return result("status unavailable", "git status unavailable");
        };
        if crate::crew::changes::dirty_status(root, &status) {
            return result("dirty", "uncommitted changes · git needs a clean tree");
        }
        let identity = ["GIT_AUTHOR_IDENT", "GIT_COMMITTER_IDENT"].iter().all(|id| git(&["var", id]).is_some());
        if !identity { return result("clean · missing Git identity", "git needs a name and email"); }
        result("clean", "")
    }
}

impl CrewNew {
    pub fn new(ctx: &Ctx, cwd: &str) -> Result<Self> {
        let cfg = &ctx.cfg.crew;
        let mut presets: Vec<String> = ["default", "cheap", "review-only"].map(str::to_owned).into();
        presets.extend(cfg.presets.keys().filter(|name| !matches!(name.as_str(), "default" | "cheap" | "review-only")).cloned());
        let mut form = Self {
            title: Input::default(), cwd: cwd.into(), changes: if cfg.changes == Changes::Off { Changes::Off } else { Changes::Snapshots }, approvals: cfg.approvals,
            questions: cfg.questions, routing: Routing::default(), preset: "default".into(), roles: cfg.preset("default")?,
            mock_script: std::env::var_os("FRAG_CREW_MOCK_SCRIPT").map(|path| crate::crew::cli::script(Path::new(&path))).transpose()?,
            error: None, starting: false, continues: None, from: None, fallback: None, track: Input::default(), presets, field: 0, git: String::new(),
            git_reason: "enter a folder", changes_manual: cfg.changes == Changes::Off,
            git_wanted: None, git_job: None, editing: None, recent: None, paths: None, path_choice: None, picker: None, scroll: 0, quotas: Vec::new(), overwrite: None, size: None,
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
        form.title = format!("Continue: {}", session.title).into();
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

    fn git_allowed(&self) -> bool { self.git_reason.is_empty() }

    fn set_changes(&mut self, mode: Changes) {
        let fields = self.fields();
        let focus = fields[self.field.min(fields.len() - 1)];
        self.changes = mode;
        if focus == Field::Track && mode != Changes::Snapshots { self.paths = None; }
        self.field = self.fields().iter().position(|field| *field == focus)
            .or_else(|| self.fields().iter().position(|field| *field == Field::Changes)).unwrap_or(0);
    }

    fn refresh_folder(&mut self, ctx: &Ctx) {
        self.folder_changed(ctx, Instant::now());
    }

    fn folder_changed(&mut self, ctx: &Ctx, at: Instant) {
        self.git_job = None;
        let folder = folder_path(&ctx.paths.home, &self.cwd);
        let is_home = folder.as_deref() == Some(ctx.paths.home.as_path());
        self.git_wanted = folder.filter(|_| !is_home).map(|path| (path, at));
        (self.git, self.git_reason) = if is_home {
            ("home folder · git status skipped".into(), "home folder · git status skipped")
        } else if self.git_wanted.is_some() {
            ("reading…".into(), "reading folder status…")
        } else { (String::new(), "enter a folder") };
        if !self.changes_manual { self.set_changes(Changes::Snapshots); }
        self.want_size(ctx, at);
    }

    fn poll_git(&mut self, ctx: &Ctx) {
        if let Some(job) = &self.git_job {
            match job.poll() {
                Err(TryRecvError::Empty) => return,
                Ok(result) => {
                    self.git = result.note;
                    self.git_reason = result.reason;
                    if self.git_allowed() && !self.changes_manual { self.set_changes(Changes::Git); }
                }
                Err(TryRecvError::Disconnected) => {
                    self.git = "git status unavailable".into();
                    self.git_reason = "git status unavailable";
                }
            }
            self.git_job = None;
        }
        if self.git_wanted.as_ref().is_none_or(|(_, at)| Instant::now() < *at) { return; }
        let Some((path, _)) = self.git_wanted.take() else { return };
        let home = ctx.paths.home.clone();
        self.git_job = Some(Job::spawn(move |cancelled| FolderGit::read(&path, &home, cancelled)));
    }

    /// Asks for a size check of the folder in the field, from `at` on. Listing a big folder takes a
    /// while: the dialog stays usable and says it when it is known.
    fn want_size(&mut self, ctx: &Ctx, at: Instant) {
        let path = folder_path(&ctx.paths.home, &self.cwd);
        let current = self.size.as_ref().filter(|check| check.generation == self.generation);
        if path.is_some() && current.is_some_and(|check| Some(&check.folder) == path.as_ref()) && self.wanted.is_none() { return; }
        self.generation += 1;
        self.wanted = path.map(|path| (path, at));
        self.poll_size(ctx);
    }

    /// Starts the wanted size check once it is due and no other check runs.
    pub fn poll_size(&mut self, ctx: &Ctx) {
        self.poll_git(ctx);
        if let Some(paths) = &mut self.paths { paths.poll(); }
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
        self.paths.as_ref().is_some_and(Search::busy) || self.git_wanted.is_some() || self.git_job.is_some() || self.wanted.is_some() || self.size.as_ref().is_some_and(|check| check.big.get().is_none())
    }

    /// The snapshot file limit when the current folder is known to be over it.
    fn big_folder(&self) -> Option<usize> {
        self.size.as_ref().filter(|check| check.generation == self.generation && check.big.get() == Some(&true)).map(|check| check.max)
    }

    #[cfg(test)]
    pub(super) fn size_state(&self) -> (usize, Option<usize>) { (self.scans, self.big_folder()) }

    pub fn folder(&mut self, ctx: &Ctx) -> Result<PathBuf> {
        self.poll_git(ctx);
        let folder = folder_path(&ctx.paths.home, &self.cwd).context("enter a folder")?;
        ensure!(folder.is_dir(), "folder does not exist");
        ensure!(self.changes != Changes::Git || self.git_allowed(), "{}", self.git_reason);
        Ok(folder)
    }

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
        self.poll_git(ctx);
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
                    Edit::Preset if ctx.cfg.crew.presets.contains_key(value.text()) && self.overwrite.as_deref() != Some(value.text()) => {
                        self.overwrite = Some(value.text().to_owned());
                        self.editing = Some((edit, value));
                        anyhow::bail!("preset {} exists: press enter again to overwrite it", self.overwrite.as_deref().unwrap());
                    }
                    Edit::Preset => return Ok(Action::Save(value.into_text())),
                    Edit::Bypass if value.text() == "bypass" => return Ok(Action::StartBypass),
                    Edit::Bypass => {
                        self.editing = Some((edit, value));
                        anyhow::bail!("type bypass to confirm");
                    }

                },
                _ => {
                    value.key_line(key);
                    self.editing = Some((edit, value));
                }
            }
            return Ok(Action::Keep);
        }
        let fields = self.fields();
        let field = fields[self.field.min(fields.len() - 1)];
        if self.path_key(ctx, field, key) { return Ok(Action::Keep); }
        match key.code {
            KeyCode::Esc => return Ok(Action::Cancel),
            KeyCode::Enter if (self.git_wanted.is_some() || self.git_job.is_some())
                && (!self.changes_manual || self.changes == Changes::Git) =>
            {
                self.expedite_git(ctx);
                anyhow::bail!("reading folder status…");
            }
            KeyCode::Enter if self.changes == Changes::Git && !self.git_allowed() =>
                anyhow::bail!("{}", self.git_reason),
            KeyCode::Enter if self.approvals == Approvals::Bypass => self.editing = Some((Edit::Bypass, Input::default())),
            KeyCode::Enter => return Ok(Action::Start),
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.paths = None;
                self.overwrite = None;
                self.editing = Some((Edit::Preset, Input::default()));
            }
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(3),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(3),
            _ if nav(&mut self.field, fields.len(), key) => {
                self.scroll = 0;
                self.paths = None;
                if field == Field::Folder { self.expedite_git(ctx); }
            }
            _ => match field {
                Field::Title => { self.title.key_line(key); }
                Field::Folder | Field::Track => {
                    let edit = if field == Field::Folder { &mut self.cwd } else { &mut self.track };
                    let old_start = (field == Field::Track && self.paths.is_some()).then(|| track_range(edit).start);
                    let changed = edit.key_line(key);
                    if changed || old_start.is_some_and(|start| start != track_range(edit).start) {
                        self.path_edited(ctx, field, changed);
                    }
                }
                _ if horizontal(key) && !matches!(field, Field::Role(_)) => self.adjust(ctx, field, key)?,
                Field::Role(role) => self.role_key(ctx, role, key)?,
                _ => {}
            }
        }
        Ok(Action::Keep)
    }

    fn expedite_git(&mut self, ctx: &Ctx) {
        if let Some((_, at)) = &mut self.git_wanted { *at = Instant::now(); }
        if let Some((_, at)) = &mut self.wanted { *at = Instant::now(); }
        self.poll_size(ctx);
    }

    fn path_edited(&mut self, ctx: &Ctx, field: Field, changed: bool) {
        self.paths = None;
        self.path_choice = None;
        let home = &ctx.paths.home;
        let base = std::env::current_dir().unwrap_or_else(|_| home.clone());
        let recent = self.recent.get_or_insert_with(|| {
            ctx.store.list_sessions(&SessionFilter { statuses: vec!["active".into(), "archived".into()],
                limit: Some(128), ..Default::default() }).unwrap_or_default()
                .into_iter().filter_map(|row| folder_path(home, &row.cwd)).collect()
        }).clone();
        let (base, query, source) = if field == Field::Folder {
            if changed { self.folder_changed(ctx, Instant::now() + SIZE_DEBOUNCE); }
            (base, self.cwd.text(), Source::Folders { home: home.clone(), recent })
        } else {
            let folder = folder_path(home, &self.cwd).unwrap_or(base);
            (folder, &self.track[track_range(&self.track)], Source::Track { home: home.clone(), recent })
        };
        self.paths = Some(Search::start(base, query.to_owned(), source));
    }

    fn path_key(&mut self, ctx: &Ctx, field: Field, key: KeyEvent) -> bool {
        let Some(paths) = &mut self.paths else { return false };
        if !matches!(field, Field::Folder | Field::Track) { return false; }
        paths.poll();
        let len = paths.matches.len();
        match key.code {
            KeyCode::Esc => self.paths = None,
            KeyCode::Down if len > 0 => self.path_choice = Some(self.path_choice.map_or(0, |i| (i + 1) % len)),
            KeyCode::Up if len > 0 => self.path_choice = Some(self.path_choice.map_or(len - 1, |i| (i + len - 1) % len)),
            KeyCode::Up | KeyCode::Down => {}
            KeyCode::Tab | KeyCode::Enter => {
                let choice = self.path_choice.or_else(|| (key.code == KeyCode::Tab).then_some(0));
                if let Some(found) = choice.and_then(|i| paths.matches.get(i)) {
                    if field == Field::Folder {
                        self.cwd.set(&found.value);
                        self.refresh_folder(ctx);
                    } else {
                        self.track.replace(track_range(&self.track), &found.value);
                    }
                } else if key.code == KeyCode::Tab {
                    return paths.busy();
                } else if field == Field::Folder {
                    self.expedite_git(ctx);
                }
                self.paths = None;
            }
            _ => return false,
        }
        self.scroll = 0;
        true
    }

    pub(super) fn paste(&mut self, ctx: &Ctx, text: &str) {
        if self.starting { return; }
        if let Some((_, picker)) = &mut self.picker { picker.paste(text); return; }
        if let Some((_, input)) = &mut self.editing { input.paste(text, false); return; }
        let field = self.fields()[self.field];
        match field {
            Field::Title => { self.title.paste(text, false); }
            Field::Folder | Field::Track => {
                let input = if field == Field::Folder { &mut self.cwd } else { &mut self.track };
                if input.paste(text, false) { self.path_edited(ctx, field, true); }
            }
            _ => {}
        }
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

    pub(super) fn picker_mut(&mut self) -> Option<&mut Picker> { self.picker.as_mut().map(|(_, p)| p) }

    pub(super) fn edit_input(&mut self) -> Option<&mut Input> { self.editing.as_mut().map(|(_, t)| t) }

    pub(super) fn click(&mut self, ctx: &Ctx, field: Field, click: Click, double: bool) -> Option<KeyCode> {
        if self.starting || self.editing.is_some() || self.picker.is_some() { return None; }
        let fields = self.fields();
        let index = fields.iter().position(|f| *f == field)?;
        if self.field != index {
            if fields.get(self.field) == Some(&Field::Folder) { self.expedite_git(ctx); }
            self.paths = None;
            self.field = self.fields().iter().position(|f| *f == field)?;
            self.scroll = 0;
        }
        match click {
            Click::Cursor(at) => match field {
                Field::Title => self.title.place(at),
                Field::Folder => self.cwd.place(at),
                Field::Track => {
                    let before = track_range(&self.track).start;
                    self.track.place(at);
                    if self.paths.is_some() && track_range(&self.track).start != before {
                        self.path_edited(ctx, field, false);
                    }
                }
                _ => {}
            }
            Click::Suggestion(i, name) => {
                if self.paths.as_ref()?.matches.get(i)?.value != name { return None; }
                self.path_choice = Some(i);
                return double.then_some(KeyCode::Enter);
            }
            Click::Control(key) => return Some(key),
            Click::Changes(mode) => self.choose_changes(mode),
            Click::Advance(n) => {
                for _ in 0..n {
                    if let Err(e) = self.adjust(ctx, field, KeyCode::Right.into()) {
                        self.error = Some(e.to_string());
                        break;
                    }
                }
            }
            Click::Focus => {}
        }
        None
    }

    fn choose_changes(&mut self, mode: Changes) {
        if mode == Changes::Git && !self.git_allowed() { return; }
        self.changes_manual = true;
        self.set_changes(mode);
    }

    fn adjust(&mut self, ctx: &Ctx, field: Field, key: KeyEvent) -> Result<()> {
        match field {
            Field::Changes => {
                let modes = if self.git_allowed() { &[Changes::Snapshots, Changes::Git, Changes::Off][..] }
                    else { &[Changes::Snapshots, Changes::Off][..] };
                self.choose_changes(cycle(modes, &self.changes, key));
            }
            Field::Approvals =>
                self.approvals = cycle(&[Approvals::Auto, Approvals::Bypass, Approvals::Ask], &self.approvals, key),
            Field::Questions =>
                self.questions = cycle(&[Questions::Ask, Questions::Assume], &self.questions, key),
            Field::Routing =>
                self.routing = cycle(&[Routing::Auto, Routing::Fixed], &self.routing, key),
            Field::Preset => {
                self.preset = cycle(&self.presets, &self.preset, key);
                self.roles = self.preset_roles(ctx, &self.preset)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn controls(&self, body: Rect, first: usize, field: Field, (lines, start): (&[Line], usize),
                cap: usize, live: &Live) {
        let target = |click| Target::New(field, click);
        let mut option = 0;
        for (dy, line) in lines.iter().enumerate() {
            let at = start + dy;
            let area = at.checked_sub(first).map_or(Rect::default(), |y| mouse::row(body, y));
            mouse::hit(area, target(Click::Focus));
            let input = match field {
                Field::Title => Some(&self.title),
                Field::Folder => Some(&self.cwd),
                Field::Track => Some(&self.track),
                _ => None,
            };
            if let Some(input) = input {
                if dy == 0 {
                    if let Some((_, Some(col))) = text_rows(self, field, self.fields().get(self.field) == Some(&field), body.width.into()) {
                        input.map_line(area, col, |i| target(Click::Cursor(i)));
                        mouse::hit(mouse::part(area, 0, 12), target(Click::Focus));
                    }
                } else if let Some(search) = &self.paths && self.fields().get(self.field) == Some(&field) {
                    let selected = self.path_choice.unwrap_or(0);
                    let i = (selected + 1).saturating_sub(cap) + dy - 1;
                    if dy <= cap && let Some(entry) = search.matches.get(i) {
                        mouse::hit(area, target(Click::Suggestion(i, entry.value.clone())));
                        mouse::hit(area, Target::Step((selected > 0).then_some(KeyCode::Up),
                            (selected + 1 < search.matches.len()).then_some(KeyCode::Down)));
                    }
                }
                continue;
            }
            if let Field::Role(role) = field {
                if dy == 0 {
                    let on = self.roles.get(&role).is_some_and(Option::is_some);
                    if on || !role.required() {
                        mouse::hit(mouse::part(area, 16, 9), target(Click::Control(KeyCode::Char(if on { 'a' } else { 'o' }))));
                    }
                    let model = model_column(self, live);
                    if on && usize::from(body.width) >= 70.max(25 + model + 9 + QUOTA) {
                        mouse::hit(mouse::part(area, 25, model), target(Click::Control(KeyCode::Char('m'))));
                        mouse::hit(mouse::part(area, 25 + model, 9), target(Click::Control(KeyCode::Char('e'))));
                    }
                }
                continue;
            }
            if field == Field::Preset {
                let current = self.presets.iter().position(|v| v == &self.preset).unwrap_or(0);
                let mut x = 0;
                for span in &line.spans {
                    if x >= 12 && let Some(n) = self.presets.iter().position(|v| v == span.content.trim()) {
                        mouse::hit(mouse::part(area, x, span.width()), target(Click::Advance((n + self.presets.len() - current) % self.presets.len())));
                    }
                    if span.content == "ctrl+s" {
                        mouse::hit(mouse::part(area, x, 22), Target::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)));
                    }
                    x += span.width();
                }
                continue;
            }
            let (current, count) = match field {
                Field::Changes => (0, 3),
                Field::Approvals => (match self.approvals { Approvals::Auto => 0, Approvals::Bypass => 1, Approvals::Ask => 2 }, 3),
                Field::Questions => (usize::from(self.questions == Questions::Assume), 2),
                Field::Routing => (usize::from(self.routing == Routing::Fixed), 2),
                _ => continue,
            };
            let text = line.to_string();
            let starts = text.match_indices('(').filter(|(i, _)| text[*i..].starts_with("( )") || text[*i..].starts_with("(•)"))
                .map(|(i, _)| Line::raw(&text[..i]).width()).collect::<Vec<_>>();
            for (i, &x) in starts.iter().enumerate() {
                let index = option;
                option += 1;
                if field == Field::Changes && !self.git_allowed() && index == 1 { continue; }
                if index >= count { continue; }
                let end = starts.get(i + 1).copied().unwrap_or(line.width());
                let action = if field == Field::Changes {
                    Click::Changes([Changes::Snapshots, Changes::Git, Changes::Off][index])
                } else { Click::Advance((index + count - current) % count) };
                mouse::hit(mouse::part(area, x, end - x), target(action));
            }
        }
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
pub(super) enum Field { Title, Folder, Changes, Track, Approvals, Questions, Routing, Preset, Role(Role) }

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Click { Focus, Changes(Changes), Cursor(usize), Suggestion(usize, String), Control(KeyCode), Advance(usize) }

pub(super) fn agent_defaults(ctx: &Ctx, agent: AgentKind) -> RoleConfig {
    let config = ctx.cfg.agent(agent);
    RoleConfig { agent, model: config.default_model.clone(), effort: config.default_effort.clone(), subagents: Vec::new() }
}

fn track_range(input: &Input) -> std::ops::Range<usize> {
    let cursor = input.before_cursor().len();
    let start = input.before_cursor().rfind(',').map_or(0, |i| i + 1);
    let end = input[cursor..].find(',').map_or(input.len(), |i| cursor + i);
    let value = &input[start..end];
    let left = start + value.len() - value.trim_start().len();
    left..(start + value.trim_end().len()).max(left)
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
/// Cells of both quota windows with their age.
const QUOTA: usize = 21;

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
    let quota = super::crew_quota::short(spec.agent, &form.quotas, width.saturating_sub(25));
    let model_width = model_column(form, live);
    let effort_width = 9;
    if width >= 70.max(25 + model_width + effort_width + QUOTA) {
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
        Field::Title | Field::Folder | Field::Track => unreachable!("text fields use the input widget"),
        Field::Changes => {
            let snapshot_note = form.big_folder().map_or_else(
                || "private snapshots of folder + extra paths; undo per task and file".into(),
                |max| format!("big folder (>{} files): tracks edited files only", file_count(max)));
            let git_note = if form.git_allowed() { "branch frag/<slug> from HEAD, one commit per accepted task" }
                else { form.git_reason };
            [(Changes::Snapshots, snapshot_note.as_str(), true),
                (Changes::Git, git_note, form.git_allowed()),
                (Changes::Off, "no tracking; the Diff tab lists edited files", true)]
                .into_iter().flat_map(|(mode, note, available)| {
                    let mut spans = radio(&mode.to_string(), form.changes == mode, available);
                    spans.push(Span::raw(" ".repeat(13 - spans.iter().map(Span::width).sum::<usize>())));
                    spans.push(Span::styled(format!("  {note}"), theme::dim()));
                    ui::wrap_line(&field_line(if mode == Changes::Snapshots { "Changes" } else { "" }, spans), width)
                }).collect()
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

fn text_rows(form: &CrewNew, field: Field, focused: bool, width: usize) -> Option<(Vec<Line<'static>>, Option<usize>)> {
    let (label, input, note, style) = match field {
        Field::Title if form.from.is_none() => ("Title", &form.title, String::new(), theme::dim()),
        Field::Folder => {
            let mut note = if form.git_allowed() { format!("✓ {}", form.git) } else { form.git.clone() };
            if let Some(max) = form.big_folder() { note.push_str(&format!(" · >{} files", file_count(max))); }
            ("Folder", &form.cwd, note, if form.git_allowed() { theme::ok() } else { theme::warn() })
        }
        Field::Track => {
            let note = if form.changes != Changes::Snapshots { "available with snapshots" }
                else if form.from.is_none() { "outside the repo; files agents edit elsewhere are added too" } else { "" };
            ("Track also", &form.track, note.into(), theme::dim())
        }
        _ => return None,
    };
    let prefix = labeled(label, focused, Vec::new());
    let note_width = Line::raw(&note).width() + 2;
    let usable = width.saturating_sub(prefix.width());
    let value_width = Line::raw(input.text()).width() + usize::from(focused);
    let show_inline = !note.is_empty() && note_width + value_width.max(7) <= usable;
    let width_for_input = if show_inline { width - note_width - usize::from(focused) } else { width };
    let active = field != Field::Track || form.changes == Changes::Snapshots;
    let (mut line, column) = input.layout_line(prefix, width_for_input, if active { theme::plain() } else { theme::dim() }, focused);
    if show_inline {
        // Leave the cursor on a blank cell when it is at the end of the value.
        line.spans.push(Span::styled(format!("  {note}"), style));
        Some((vec![line], column))
    } else if field == Field::Folder && !note.is_empty() {
        let indent = 12.min(width / 3);
        let mut lines = vec![line];
        lines.extend(ui::wrap_line(&Line::styled(note, style), width - indent).into_iter().map(|mut line| {
            line.spans.insert(0, Span::raw(" ".repeat(indent)));
            line
        }));
        Some((lines, column))
    } else {
        Some((vec![line], column))
    }
}

fn suggestion_rows(form: &CrewNew, width: usize, cap: usize) -> Vec<Line<'static>> {
    let Some(paths) = &form.paths else { return Vec::new() };
    let indent = 12.min(width / 3);
    let room = width.saturating_sub(indent + 2);
    if paths.matches.is_empty() {
        let note = if paths.busy() { "Looking for paths…" } else { "No matches" };
        return vec![Line::styled(format!("{}{}", " ".repeat(indent), ui::head_fit(note, room)), theme::dim())];
    }
    let from = form.path_choice.unwrap_or(0).saturating_sub(cap.saturating_sub(1));
    paths.matches.iter().enumerate().skip(from).take(cap).map(|(i, found)| {
        let selected = Some(i) == form.path_choice;
        let note = if Line::raw(found.value.as_str()).width() + Line::raw(found.git.as_str()).width() + 2 > room {
            found.git.strip_prefix("git repo · ").map_or_else(|| found.git.clone(), |branch| format!("git · {branch}"))
        } else { found.git.clone() };
        let note = ui::head_fit(&note, room.saturating_sub(5));
        let path = ui::tail_fit(&found.value, room.saturating_sub(Line::raw(&note).width() + 2));
        Line::from(vec![Span::raw(" ".repeat(indent)),
            Span::styled(format!("{} {path}", if selected { "▸" } else { " " }), if selected { theme::selected() } else { theme::plain() }),
            Span::styled(format!("  {note}"), theme::dim())])
    }).collect()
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
    let mut field_cursor = None;
    let suggestion_cap = usize::from(inner.height.saturating_sub(4)).clamp(1, 4);
    let mut controls = Vec::new();
    if wide { lines.push(Line::default()); }
    for field in [Field::Title, Field::Folder, Field::Changes, Field::Track, Field::Approvals, Field::Questions, Field::Routing, Field::Preset]
        .into_iter().chain(Role::ALL.map(Field::Role)) {
        if wide && matches!(field, Field::Changes | Field::Role(Role::Coordinator)) { lines.push(Line::default()); }
        if field == Field::Role(Role::Coordinator) {
            let model = model_column(form, live);
            let header = if width >= 70.max(25 + model + 9 + QUOTA) {
                format!("  Role          Agent    {}Effort   Live quota", columns("Model", model))
            } else { "  Role          Agent    Live quota".to_owned() };
            lines.push(Line::styled(header, theme::bold()));
            lines.push(Line::styled(format!("   {}", "─".repeat(width.saturating_sub(3))), theme::line()));
        }
        let start = lines.len();
        let active = focus == field && fields.contains(&field);
        if let Some((mut rows, cursor)) = text_rows(form, field, active, width) {
            if active {
                field_cursor = Some((start, cursor));
                if matches!(field, Field::Folder | Field::Track) {
                    let suggestions = suggestion_rows(form, width, suggestion_cap);
                    let end = start + 1 + suggestions.len();
                    rows.splice(1..1, suggestions);
                    focused = start..end;
                }
            }
            lines.extend(rows);
        } else {
            lines.extend(field_rows(form, field, active, live, width));
        }
        if fields.contains(&field) { controls.push((field, start..lines.len())); }
        if field == focus && focused.start != start { focused = start..lines.len(); }
    }
    let note = if form.from.is_some() {
        "The crew starts with the history of this session from frag; the native session stays as it is."
    } else { "Coordinator and Executor are required; Planner, Tester and Reviewer can be off." };
    lines.extend(ui::wrap_line(&Line::styled(format!("  {note}"), theme::dim()), width));
    let mut status = Vec::new();
    let mut status_cursor = None;
    if let Some((edit, value)) = &form.editing {
        let (label, apply) = match edit {
            Edit::Preset => ("Save roles as preset", "Save"),
            Edit::Bypass => ("Bypass skips write approvals. Type bypass to confirm", "Confirm"),
        };
        let keys = picker::keys(&[("enter", apply), ("esc", "Cancel")]);
        let label = format!("{label} › ");
        let mut prefix = Line::styled(label, theme::warn().patch(theme::bold()));
        if prefix.width() + keys.width() + 10 > width {
            status.extend(ui::wrap_line(&prefix, width));
            prefix = Line::default();
        }
        let room = width.saturating_sub(keys.width() + 3).max(1);
        let (mut line, cursor) = value.line(prefix, room, theme::plain(), true);
        let row = status.len();
        line.spans.push(Span::raw("   "));
        line.spans.extend(keys.spans);
        status.push(line);
        status_cursor = Some((row, cursor));
    }
    if let Some(error) = &form.error { status.extend(ui::wrap_line(&Line::styled(error.clone(), theme::warn()), width)); }
    let start = if form.from.is_some() { "Continue" } else { "Start" };
    let mut keys = vec![("enter", start)];
    if form.paths.is_some() && matches!(focus, Field::Folder | Field::Track) {
        keys = vec![("tab", "Complete"), ("↑↓", "Choose"), ("enter", "Accept"), ("esc", "Close")];
    } else if let Field::Role(role) = focus {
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
    let status_start = status_cursor.map_or(0, |(row, _)| (row + 1).saturating_sub(status_rows));
    let body_rows = usize::from(inner.height - footer_rows) - status_rows;
    if lines.len() > body_rows && footer.len() == 1 {
        footer[0] = right_hint(footer[0].clone(), picker::keys(&[("Pg↑↓", "Scroll")]), width);
    }
    let first = focused.end.saturating_sub(body_rows).min(focused.start);
    let first = first.saturating_add_signed(form.scroll as isize).min(lines.len().saturating_sub(body_rows));
    if form.editing.is_none() {
        let body = Rect { height: body_rows as u16, ..inner };
        mouse::hit(body, Target::Step((first > 0).then_some(KeyCode::PageUp),
            (first + body_rows < lines.len()).then_some(KeyCode::PageDown)));
        for (field, range) in controls {
            form.controls(body, first, field, (&lines[range.clone()], range.start), suggestion_cap, live);
        }
    }
    frame.render_widget(Paragraph::new(lines.into_iter().skip(first).take(body_rows).collect::<Vec<_>>()),
        Rect { height: body_rows as u16, ..inner });
    let y = inner.bottom() - footer_rows;
    if let Some((_, text)) = &form.editing {
        if let Some((at, Some(col))) = status_cursor && at >= status_start {
            let area = mouse::row(Rect { y: y - status_rows as u16, height: status_rows as u16, ..inner }, at - status_start);
            text.mouse_line(area, col);
            mouse::hints(area, &status[at]);
        }
    } else {
        for (i, line) in footer.iter().enumerate() {
            mouse::hints(mouse::row(Rect { y, height: footer_rows, ..inner }, i), line);
        }
    }
    frame.render_widget(Paragraph::new(status.into_iter().skip(status_start).take(status_rows).collect::<Vec<_>>()),
        Rect { y: y - status_rows as u16, height: status_rows as u16, ..inner });
    frame.render_widget(Paragraph::new(footer), Rect { y, height: footer_rows, ..inner });

    if form.picker.is_none() {
        if let Some((row, cursor)) = status_cursor.filter(|(row, _)| *row >= status_start) {
            crew_input::place_cursor(frame, Rect { y: y - status_rows as u16, height: status_rows as u16, ..inner }, cursor, row - status_start);
        } else if let Some((row, cursor)) = field_cursor.filter(|(row, _)| *row >= first) {
            crew_input::place_cursor(frame, Rect { height: body_rows as u16, ..inner }, cursor, row - first);
        }
    }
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
        std::fs::create_dir(dir.path().join("other"))?;
        form.cwd = "~/other".into();
        let (release, stalled) = std::sync::mpsc::channel();
        let (finished, done) = std::sync::mpsc::channel();
        form.git_job = Some(Job::spawn(move |cancelled| {
            stalled.recv_timeout(Duration::from_secs(4)).unwrap();
            finished.send(cancelled.load(std::sync::atomic::Ordering::Relaxed)).unwrap();
            FolderGit { note: "old repo".into(), reason: "" }
        }));
        form.refresh_folder(&ctx);
        wait(&mut form, &ctx);
        assert_eq!(form.git, "not a git repo");
        release.send(())?;
        assert!(done.recv_timeout(Duration::from_secs(1))?);
        form.poll_git(&ctx);
        assert_eq!(form.git, "not a git repo");
        assert!(!form.git_allowed());
        Ok(())
    }

    fn wait(form: &mut CrewNew, ctx: &Ctx) {
        let until = Instant::now() + Duration::from_secs(4);
        while form.size_busy() {
            form.poll_size(ctx);
            assert!(Instant::now() < until, "folder or path search timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn key(form: &mut CrewNew, ctx: &Ctx, code: KeyCode) -> Result<Action> {
        form.key(ctx, &mut Live::off(), KeyEvent::from(code))
    }

    #[test]
    fn path_keys_keep_typed_folders_and_replace_the_current_track_entry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for path in ["project/child", "project-extra", "other"] {
            std::fs::create_dir_all(dir.path().join(path))?;
        }
        let ctx = Ctx { paths: Paths::with_home(dir.path()), store: Store::open_in_memory()?, cfg: Config::default() };
        let mut form = CrewNew::new(&ctx, "")?;
        key(&mut form, &ctx, KeyCode::Tab)?;
        form.paste(&ctx, "~/pro");
        wait(&mut form, &ctx);
        key(&mut form, &ctx, KeyCode::Tab)?;
        assert_eq!(form.cwd.text(), "~/project");
        assert!(form.paths.is_none());

        form.cwd.clear();
        form.paste(&ctx, "~/project");
        wait(&mut form, &ctx);
        assert!(form.paths.as_ref().unwrap().matches.iter().any(|m| m.value == "~/project/child"));
        assert!(matches!(key(&mut form, &ctx, KeyCode::Enter)?, Action::Keep));
        assert_eq!(form.cwd.text(), "~/project");

        form.cwd.clear();
        form.paste(&ctx, "~/pro");
        wait(&mut form, &ctx);
        key(&mut form, &ctx, KeyCode::Up)?;
        assert!(form.path_choice.is_some());
        key(&mut form, &ctx, KeyCode::Down)?;
        assert_eq!(form.path_choice, Some(0));
        key(&mut form, &ctx, KeyCode::Enter)?;
        assert_eq!(form.cwd.text(), "~/project");

        key(&mut form, &ctx, KeyCode::Tab)?;
        key(&mut form, &ctx, KeyCode::Tab)?;
        std::fs::write(dir.path().join("project/notes.txt"), "")?;
        form.paste(&ctx, "~/other, no, later");
        for _ in 0..7 { key(&mut form, &ctx, KeyCode::Left)?; }
        wait(&mut form, &ctx);
        key(&mut form, &ctx, KeyCode::Tab)?;
        assert_eq!(form.track.text(), "~/other, notes.txt, later");

        form.cwd.clear();
        form.field = 1;
        form.paste(&ctx, "~/pro");
        form.cwd.clear();
        form.paste(&ctx, "~/othe");
        wait(&mut form, &ctx);
        let matches = &form.paths.as_ref().unwrap().matches;
        assert_eq!(matches.iter().map(|m| m.value.as_str()).collect::<Vec<_>>(), ["~/other"]);
        assert!(matches!(key(&mut form, &ctx, KeyCode::Esc)?, Action::Keep));
        assert!(form.paths.is_none());
        assert!(matches!(key(&mut form, &ctx, KeyCode::Esc)?, Action::Cancel));
        Ok(())
    }

    #[test]
    fn folder_probe_selects_git_and_respects_manual_tracking_and_off_default() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("repo");
        std::fs::create_dir(&root)?;
        let git = |path, args: &[&str]| -> Result<()> {
            let output = path_search::git_command(path).args(args).output()?;
            ensure!(output.status.success(), "git: {}", String::from_utf8_lossy(&output.stderr));
            Ok(())
        };
        let init = |path| -> Result<()> {
            git(path, &["init", "-q", "-b", "base"])?;
            git(path, &["config", "user.name", "Fixture"])?;
            git(path, &["config", "user.email", "fixture@example.test"])?;
            git(path, &["-c", "commit.gpgsign=false", "commit", "-q", "--allow-empty", "-m", "Base"])
        };
        init(&root)?;
        let mut ctx = Ctx { paths: Paths::with_home(dir.path()), store: Store::open_in_memory()?, cfg: Config::default() };
        let mut form = CrewNew::new(&ctx, "~/repo")?;
        wait(&mut form, &ctx);
        assert_eq!(form.changes, Changes::Git);
        assert!(form.git.contains("git repo · base · clean"));
        key(&mut form, &ctx, KeyCode::Down)?;
        key(&mut form, &ctx, KeyCode::Down)?;
        key(&mut form, &ctx, KeyCode::Left)?;
        assert_eq!(form.changes, Changes::Snapshots);
        form.cwd.set("~/repo/");
        form.refresh_folder(&ctx);
        wait(&mut form, &ctx);
        assert_eq!(form.changes, Changes::Snapshots, "a manual choice beats a later probe");

        ctx.cfg.crew.changes = Changes::Off;
        let mut off = CrewNew::new(&ctx, "~/repo")?;
        wait(&mut off, &ctx);
        assert_eq!(off.changes, Changes::Off);

        git(&root, &["config", "user.name", ""])?;
        git(&root, &["config", "user.email", ""])?;
        assert_eq!(FolderGit::read(&root, dir.path(), &AtomicBool::new(false)).reason, "git needs a name and email");
        init(dir.path())?;
        let home = CrewNew::new(&ctx, "~")?;
        assert!(home.git_wanted.is_none() && home.git_job.is_none());
        assert_eq!(home.git_reason, "home folder · git status skipped");
        Ok(())
    }

}
