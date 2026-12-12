use super::{app::{folder_path, nav, text_edit}, crew_state::role_name, theme};
use crate::cli::Ctx;
use crate::crew::{config::{CrewConfig, RoleConfig, Roles}, driver::{DriverSource, RealFactory, mock::Script}, model::{Approvals, Changes, Questions, Role}};
use crate::model::AgentKind;
use crate::store::SessionRow;
use anyhow::{Context, Result, ensure};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, layout::Rect, text::Line, widgets::{Clear, Paragraph}};
use std::{path::{Path, PathBuf}, process::Command, sync::{Arc, OnceLock}, time::{Duration, Instant}};

pub struct CrewNew {
    pub title: String,
    pub cwd: String,
    pub changes: Changes,
    pub approvals: Approvals,
    pub questions: Questions,
    pub preset: String,
    pub roles: Roles,
    pub mock_script: Option<Script>,
    pub error: Option<String>,
    /// The older session this crew continues; its history is read when the crew starts.
    pub continues: Option<String>,
    /// Replaces disabled agents in the preset of a continued session.
    fallback: Option<RoleConfig>,
    track: String,
    presets: Vec<String>,
    field: usize,
    git: String,
    git_allowed: bool,
    /// Git mode is blocked only by uncommitted changes: a review-only crew starts in snapshots then.
    git_dirty: bool,
    editing: Option<(Edit, String)>,
    /// 5h quota used per agent, set by `App::tick` from the live service.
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
enum Edit { Preset, Model(Role), Effort(Role), Bypass }

pub(super) enum Action { Keep, Cancel, Start, StartBypass, Save(String) }

fn git_output(path: &Path, args: &[&str]) -> Option<String> {
    let mut git = Command::new("git");
    for (key, _) in std::env::vars_os().filter(|(key, _)| key.as_encoded_bytes().starts_with(b"GIT_")) {
        git.env_remove(key);
    }
    let output = git.current_dir(path).args(["-c", "core.fsmonitor=false"]).args(args).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim_end().to_owned())
}

impl CrewNew {
    pub fn new(ctx: &Ctx, cwd: &str) -> Result<Self> {
        let cfg = &ctx.cfg.crew;
        let mut presets: Vec<String> = ["default", "cheap", "review-only"].map(str::to_owned).into();
        presets.extend(cfg.presets.keys().filter(|name| !matches!(name.as_str(), "default" | "cheap" | "review-only")).cloned());
        let mut form = Self {
            title: String::new(), cwd: cwd.into(), changes: cfg.changes, approvals: cfg.approvals,
            questions: cfg.questions, preset: "default".into(), roles: cfg.preset("default")?,
            mock_script: std::env::var_os("FRAG_CREW_MOCK_SCRIPT").map(|path| crate::crew::cli::script(Path::new(&path))).transpose()?,
            error: None, continues: None, fallback: None, track: String::new(), presets, field: 0, git: String::new(),
            git_allowed: false, git_dirty: false, editing: None, quotas: Vec::new(), overwrite: None, size: None,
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
        let mut form = Self::new(ctx, &session.cwd)?;
        form.title = format!("Continue: {}", session.title);
        form.continues = Some(session.id.clone());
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

    fn refresh_folder(&mut self, ctx: &Ctx) {
        self.git_allowed = false;
        self.git_dirty = false;
        self.want_size(ctx, Instant::now());
        self.git = (|| {
            let path = folder_path(&ctx.paths.home, &self.cwd)?;
            if !path.is_dir() {
                return Some("folder does not exist".into());
            }
            let Some(root) = git_output(&path, &["rev-parse", "--show-toplevel"]) else {
                return Some("not a git repo".into());
            };
            let branch = git_output(&path, &["symbolic-ref", "--short", "HEAD"]);
            let clean = git_output(&path, &["status", "--porcelain", "--untracked-files=all", "--ignore-submodules=none"])
                .is_some_and(|status| status.is_empty());
            let root_selected = path.canonicalize().ok().as_deref() == Some(Path::new(&root));
            let committed = git_output(&path, &["rev-parse", "--verify", "HEAD"]).is_some();
            self.git_allowed = root_selected && branch.is_some() && clean && committed;
            self.git_dirty = root_selected && branch.is_some() && !clean && committed;
            Some(format!("git repo · {} · {}{}", branch.as_deref().unwrap_or("detached"),
                if clean { "clean" } else { "dirty" }, if root_selected { "" } else { " · choose repo root for git mode" }))
        })().unwrap_or_default();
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
        self.wanted.is_some() || self.size.as_ref().is_some_and(|check| check.big.get().is_none())
    }

    /// The snapshot file limit when the current folder is known to be over it.
    fn big_folder(&self) -> Option<usize> {
        self.size.as_ref().filter(|check| check.generation == self.generation && check.big.get() == Some(&true)).map(|check| check.max)
    }

    #[cfg(test)]
    pub(super) fn size_state(&self) -> (usize, Option<usize>) { (self.scans, self.big_folder()) }

    pub fn folder(&mut self, ctx: &Ctx) -> Result<PathBuf> {
        self.refresh_folder(ctx);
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
        if self.git_dirty { "git needs a clean tree: commit/stash or pick snapshots" }
        else { "git needs a clean repository root on a branch with a commit" }
    }

    fn review_snapshots(&self) -> bool { self.changes == Changes::Git && !self.git_allowed && self.git_dirty && self.preset == "review-only" }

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

    pub(super) fn key(&mut self, ctx: &Ctx, key: KeyEvent) -> Result<Action> {
        self.error = None;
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
                    Edit::Model(role) | Edit::Effort(role) => {
                        if let Some(spec) = self.roles.get_mut(&role).and_then(Option::as_mut) {
                            if matches!(edit, Edit::Model(_)) { spec.model = value; } else { spec.effort = value; }
                        }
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
            KeyCode::Enter if self.changes == Changes::Git && { self.refresh_folder(ctx); !self.git_ok() } =>
                anyhow::bail!("{}", self.git_blocked()),
            KeyCode::Enter if self.approvals == Approvals::Bypass => self.editing = Some((Edit::Bypass, String::new())),
            KeyCode::Enter => return Ok(Action::Start),
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.editing = Some((Edit::Preset, String::new()));
            }
            _ if nav(&mut self.field, fields.len(), key) => {
                if field == Field::Folder { self.refresh_folder(ctx); }
            }
            _ => match field {
                Field::Title => { text_edit(&mut self.title, key); }
                Field::Folder => {
                    if text_edit(&mut self.cwd, key) {
                        self.want_size(ctx, Instant::now() + SIZE_DEBOUNCE);
                        self.git_allowed = false;
                        self.git_dirty = false;
                        self.git = "checking on field exit".into();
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
        match key.code {
            KeyCode::Left | KeyCode::Right | KeyCode::Char('a') => {
                let agent = cycle(&AgentKind::ALL, &spec.agent, key);
                *spec = agent_defaults(ctx, agent);
            }
            KeyCode::Char('m') => self.editing = Some((Edit::Model(role), spec.model.clone())),
            KeyCode::Char('e') => self.editing = Some((Edit::Effort(role), spec.effort.clone())),
            _ => {}
        }
        Ok(())
    }

    fn fields(&self) -> Vec<Field> {
        let mut fields = vec![Field::Title, Field::Folder, Field::Changes];
        if self.changes == Changes::Snapshots { fields.push(Field::Track); }
        fields.extend([Field::Approvals, Field::Questions, Field::Preset]);
        fields.extend(Role::ALL.map(Field::Role));
        fields
    }

    fn field_text(&self, field: Field) -> String {
        match field {
            Field::Title => format!("Title         {}", self.title),
            Field::Folder => format!("Folder        {} · {}", self.cwd, self.git),
            Field::Changes => {
                let note = match self.changes {
                    Changes::Snapshots => "private snapshots and undo",
                    Changes::Git if self.review_snapshots() => "dirty tree: review-only uses snapshots",
                    Changes::Git if !self.git_ok() && self.git != "checking on field exit" => self.git_blocked(),
                    Changes::Git => "session branch and task commits",
                    Changes::Off => "edited paths only",
                };
                match self.big_folder().filter(|_| self.changes == Changes::Snapshots) {
                    Some(max) => {
                        let max = if max % 1000 == 0 { format!("{}k", max / 1000) } else { max.to_string() };
                        format!("Changes       {} · big folder (>{max} files): tracks edited files only", self.changes)
                    }
                    None => format!("Changes       {} · {note}", self.changes),
                }
            }
            Field::Track => format!("Track also    {}", self.track),
            Field::Approvals => format!("Approvals     {}", self.approvals),
            Field::Questions => format!("Questions     {}", if self.questions == Questions::Ask { "ask when unclear" } else { "assume and list" }),
            Field::Preset => format!("Preset        {}", self.preset),
            Field::Role(role) => self.roles.get(&role).and_then(Option::as_ref).map_or_else(
                || format!("{:<14}off", role_name(role)), |spec| {
                    let quota = self.quotas.iter().find(|(agent, _)| *agent == spec.agent).map_or("—", |(_, quota)| quota);
                    format!("{:<14}{:<11} {:<19} {:<8} {quota}", role_name(role), spec.agent.name(), spec.model, spec.effort)
                }),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field { Title, Folder, Changes, Track, Approvals, Questions, Preset, Role(Role) }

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

pub(super) fn draw(frame: &mut Frame, form: &CrewNew) {
    let area = frame.area();
    let fields = form.fields();
    let wide = area.width >= 70 && area.height >= 17;
    let width = area.width.min(92);
    // A row whose note does not fit puts the note on wrapped lines under it, below the value column.
    let block = super::ui::pane(if form.continues.is_some() { "Continue as a crew" } else { "New session" }, true);
    let room_w = usize::from(block.inner(Rect::new(0, 0, width, 3)).width);
    let groups: Vec<Vec<String>> = fields.iter().map(|&field| {
        let text = form.field_text(field);
        let split = matches!(field, Field::Folder | Field::Changes).then(|| text.get(14..)
            .and_then(|value| value.find(" · ")).map(|at| 14 + at)).flatten();
        match split.filter(|_| text.chars().count() > room_w) {
            Some(at) => std::iter::once(text[..at].to_owned()).chain(super::app::wrap_text(&text[at + " · ".len()..], room_w.saturating_sub(14))
                .into_iter().map(|line| format!("{:14}{line}", ""))).collect(),
            None => vec![text],
        }
    }).collect();
    let total: usize = groups.iter().map(Vec::len).sum();
    let error_extra = form.error.as_deref().map_or(0, |error| super::app::wrap_text(error, room_w).len().saturating_sub(1));
    let height = (total as u16 + error_extra as u16 + if wide { 6 } else { 5 }).min(area.height);
    let rect = Rect::new(area.x + (area.width - width) / 2, area.y + (area.height - height) / 2, width, height);
    let inner = block.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);
    // An error wraps (a narrow terminal would cut the reason); the prompt keeps one line.
    let error = form.error.as_deref().map(|error| super::app::wrap_text(error, room_w)).unwrap_or_default();
    let status = error.len().max(1) as u16;
    let room = usize::from(inner.height.saturating_sub(1 + status + u16::from(wide)));
    // The first field shown: as many fields before the selected one as fit with all of its lines.
    let selected = form.field.min(fields.len() - 1);
    let mut first = selected;
    let mut used = groups[selected].len();
    while first > 0 && used + groups[first - 1].len() <= room {
        first -= 1;
        used += groups[first].len();
    }
    let mut lines = Vec::new();
    for (i, &field) in fields.iter().enumerate().skip(first) {
        if wide && field == Field::Role(Role::Coordinator) {
            lines.push(Line::styled("Role          Agent       Model               Effort   5h used", theme::bold()));
        }
        let style = if i == form.field { theme::selected() } else { theme::plain() };
        lines.extend(groups[i].iter().map(|line| Line::styled(line.clone(), style)));
    }
    lines.truncate(room + usize::from(wide));
    let prompt = form.editing.as_ref().map(|(edit, text)| {
        let label = match edit { Edit::Preset => "Preset name", Edit::Model(_) => "Model", Edit::Effort(_) => "Effort",
            Edit::Bypass => "Bypass skips write approvals. Type bypass to confirm" };
        format!("{label}  {text}▏")
    });
    let hint = if form.editing.is_some() { "enter Confirm · esc Back" }
        else if matches!(fields.get(form.field), Some(Field::Role(_))) { "enter Start · a Agent m Model e Effort o Off" }
        else { "enter Start · tab Field · ←→ Pick · ^s Save" };
    if error.is_empty() {
        lines.push(Line::styled(prompt.unwrap_or_default(), theme::warn()));
    }
    lines.extend(error.into_iter().map(|line| Line::styled(line, theme::warn())));
    lines.push(Line::styled(hint, theme::key()));
    frame.render_widget(Paragraph::new(lines), inner);
}
