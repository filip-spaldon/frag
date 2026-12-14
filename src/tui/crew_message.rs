use super::{Action, Console, RoleEdit, live_picker, role_name, theme};
use crate::{
    cli::Ctx,
    crew::{images::{self, Draft}, engine::Command, model::{Changes, Questions, Role, Routing, TaskStatus}},
    tui::{crew_input::Input, path_search::{Job, Search, Source}, ui},
};
use anyhow::{Result, ensure};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::{Line, Span};
use std::{ops::Range, path::Path, process, sync::{atomic::AtomicBool, mpsc::TryRecvError}, time::{Duration, Instant}};

#[derive(Default)]
pub(super) struct Message {
    menu: Option<Menu>,
    pub images: Vec<Draft>,
    clipboard: Option<Job<Result<Vec<u8>>>>,
}

struct Menu {
    kind: Kind,
    index: usize,
}

enum Kind {
    Slash,
    Mention { range: Range<usize>, query: String, search: Search },
    Choices { title: String, rows: Vec<Row> },
    Subagents(Role, Vec<String>),
}

#[derive(Clone, Copy)]
enum RoleAction { Agent, Model, Effort, Toggle, Subagents }

#[derive(Clone)]
enum Pick {
    Slash(&'static str),
    Mention(Role),
    File(String),
    Submit(Command),
    Preset(String),
    Role(Role, RoleAction),
    Toggle(Role, bool),
    Subagent(Role, String),
    Edit(RoleEdit),
}

struct Row { label: String, hint: String, pick: Pick }

impl Row {
    fn new(label: impl Into<String>, hint: impl Into<String>, pick: Pick) -> Self {
        Self { label: label.into(), hint: hint.into(), pick }
    }
}

impl Console {
    pub(super) fn select_message(&mut self, index: usize) {
        if let Some(menu) = &mut self.message.menu { menu.index = index; }
    }

    pub(super) fn message_controls(&self, area: ratatui::layout::Rect) {
        use crate::tui::mouse::{self, Target};
        let Some(menu) = &self.message.menu else { return };
        let (_, rows) = menu.rows(self);
        let selected = menu.index.min(rows.len().saturating_sub(1));
        let first = (selected + 1).saturating_sub(area.height as usize);
        for (i, row) in rows.iter().enumerate().skip(first).take(area.height.into()) {
            mouse::hit(mouse::row(area, i - first), Target::Console(super::Pointer::Menu(i, row.label.clone())));
        }
    }

    pub(super) fn cancel_message_menu(&mut self) -> bool { self.message.menu.take().is_some() }

    pub(super) fn cancel_clipboard(&mut self) -> bool { self.message.clipboard.take().is_some() }

    pub(super) fn message_menu_open(&self) -> bool { self.message.menu.is_some() }

    pub(super) fn choosing_message_option(&self) -> bool {
        self.message.menu.as_ref().is_some_and(|menu| matches!(menu.kind, Kind::Choices { .. } | Kind::Subagents(..)))
    }

    fn composer(&mut self) -> &mut Input { self.question_command.as_mut().unwrap_or(&mut self.input) }

    pub(super) fn update_message_menu(&mut self) {
        let input = self.active_input();
        let before = input.before_cursor();
        if self.choosing_message_option() { return; }
        if before.trim_start().strip_prefix('/').is_some_and(|query| !query.chars().any(char::is_whitespace))
            && before.len() == input.len()
        {
            self.message.menu = Some(Menu { kind: Kind::Slash, index: 0 });
        } else if self.answer.is_none() && !input.trim_start().starts_with('/') {
            let start = before.rfind(char::is_whitespace).map_or(0, |at| at + before[at..].chars().next().unwrap().len_utf8());
            if let Some(query) = before[start..].strip_prefix('@') {
                let end = input[before.len()..].find(char::is_whitespace).map_or(input.len(), |at| before.len() + at);
                let range = start..end;
                let query = query.to_owned();
                if let Some(Menu { kind: Kind::Mention { range: old, query: previous, .. }, .. }) = &mut self.message.menu
                    && query == *previous
                {
                    *old = range;
                    return;
                }
                let search = Search::start(self.data.tracker.cwd.clone(), query.clone(), Source::Files);
                self.message.menu = Some(Menu { kind: Kind::Mention { range, query, search }, index: 0 });
            } else {
                self.message.menu = None;
            }
        } else {
            self.message.menu = None;
        }
    }

    pub(super) fn message_key(&mut self, ctx: &Ctx, key: KeyEvent) -> Result<(bool, Option<Action>)> {
        let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
        if !self.panel && self.answer.is_none() && self.question_command.is_none()
            && !self.read_only() && key.code == KeyCode::Char('v') && key.modifiers == KeyModifiers::CONTROL
        {
            self.image_room()?;
            if self.message.clipboard.is_none() { self.message.clipboard = Some(Job::spawn(clipboard)); }
            return Ok((true, None));
        }
        let Some(mut menu) = self.message.menu.take() else { return Ok((false, None)); };
        let (_, rows) = menu.rows(self);
        let at = menu.index.min(rows.len().saturating_sub(1));
        match key.code {
            KeyCode::Up => menu.index = at.saturating_sub(1),
            KeyCode::Down => menu.index = (at + 1).min(rows.len().saturating_sub(1)),
            KeyCode::Enter | KeyCode::Tab if plain => {
                if let Some(row) = rows.get(at) {
                    let pick = row.pick.clone();
                    return self.pick_message(ctx, menu, pick).map(|action| (true, action));
                }
                if matches!(menu.kind, Kind::Mention { .. }) {
                    return Ok((false, None));
                }
                if matches!(menu.kind, Kind::Slash) && key.code == KeyCode::Enter && self.active_input().trim() != "/" {
                    anyhow::bail!("unknown command {}", self.active_input().trim());
                }
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                self.message.menu = Some(menu);
                return Ok((false, None));
            }
            _ if matches!(menu.kind, Kind::Slash | Kind::Mention { .. }) => {
                self.message.menu = Some(menu);
                return Ok((false, None));
            }
            _ => {}
        }
        self.message.menu = Some(menu);
        Ok((true, None))
    }

    pub(super) fn open_message_command(&mut self, ctx: &Ctx, name: &str) -> Result<Option<Action>> {
        let selected = format!("/{name}");
        let mode = |value: &str, current: &str, command| Row::new(value,
            if value == current { "current" } else { "" }, Pick::Submit(command));
        let current = &self.data.row;
        let options = match name {
            "changes" => [Changes::Snapshots, Changes::Git, Changes::Off].into_iter()
                .map(|value| mode(&value.to_string(), &current.changes, Command::Changes(value))).collect(),
            "questions" => [Questions::Ask, Questions::Assume].into_iter()
                .map(|value| mode(&value.to_string(), &self.data.runtime.config.questions.to_string(), Command::Questions(value))).collect(),
            "routing" => [Routing::Auto, Routing::Fixed].into_iter()
                .map(|value| mode(&value.to_string(), &self.data.runtime.routing.to_string(), Command::Routing(value))).collect(),
            "preset" => ["default", "cheap", "review-only"].into_iter().chain(ctx.cfg.crew.presets.keys().map(String::as_str)
                .filter(|name| !matches!(*name, "default" | "cheap" | "review-only")))
                .map(|name| Row::new(name, if name == current.preset { "current" } else { "" }, Pick::Preset(name.into()))).collect(),
            "agent" | "model" | "effort" | "role" | "subagents" => {
                let action = match name {
                    "agent" => RoleAction::Agent, "model" => RoleAction::Model, "effort" => RoleAction::Effort,
                    "role" => RoleAction::Toggle, _ => RoleAction::Subagents,
                };
                Role::ALL.into_iter().filter(|role| match action {
                    RoleAction::Toggle => !role.required(),
                    RoleAction::Subagents => current.roles.get(role).is_some_and(Option::is_some)
                        && role.access() != crate::crew::model::Access::ToolsOnly,
                    _ => current.roles.get(role).is_some_and(Option::is_some),
                }).map(|role| {
                    let hint = current.roles.get(&role).and_then(Option::as_ref).map_or_else(|| "off".into(),
                        |spec| match action {
                            RoleAction::Agent => spec.agent.name().into(),
                            RoleAction::Model => self.shown_role_pick(spec).0,
                            RoleAction::Effort => self.shown_role_pick(spec).1,
                            RoleAction::Toggle => "on".into(),
                            RoleAction::Subagents => "choose subagents".into(),
                        });
                    Row::new(role_name(role), hint, Pick::Role(role, action))
                }).collect()
            }
            "rename" => {
                self.composer().clear();
                self.role_edit = Some((RoleEdit::Rename, self.data.title.clone().into()));
                return Ok(None);
            }
            "pause" => vec![Row::new("Pause crew", &current.status, Pick::Submit(Command::Pause))],
            "resume" => vec![
                Row::new("Resume crew", &current.status, Pick::Submit(
                    if current.status == "stopped" { Command::Restart } else { Command::Resume })),
                Row::new("Resume with message", "Send to Coordinator", Pick::Edit(RoleEdit::Resume)),
            ],
            "stop" => vec![Row::new("Stop crew", &current.status, Pick::Submit(Command::Stop))],
            "steer" => vec![Row::new("Send direction", &current.status, Pick::Edit(RoleEdit::Steer))],
            "fix" => std::iter::once(Row::new("Describe a fix", "", Pick::Edit(RoleEdit::Fix)))
                .chain(self.data.tasks.iter().filter(|task| task.status == TaskStatus::Proposed)
                    .map(|task| Row::new(format!("#{} {}", task.ord, task.input.title), "proposed", Pick::Submit(
                        Command::RunTasks(vec![task.ord], None))))).collect(),
            "undo" => self.data.tasks.iter().rev().filter_map(|task| {
                let tracker = self.data.tracker.task_tracker(task.id);
                let change = tracker.tasks.get(&task.id)?;
                let undo = tracker.mode != Changes::Off && change.before.is_some() && change.after.is_some()
                    && (tracker.mode == Changes::Snapshots || change.accepted && change.before != change.after);
                undo.then(|| Row::new(format!("#{} {}", task.ord, task.input.title), tracker.mode.to_string(),
                    Pick::Edit(RoleEdit::Undo(task.id, task.ord))))
            }).collect(),
            _ => anyhow::bail!("unknown command {selected}"),
        };
        self.composer().clear();
        self.message.menu = Some(Menu::choices(selected, options));
        Ok(None)
    }

    fn shown_role_pick(&self, spec: &crate::crew::config::RoleConfig) -> (String, String) {
        let (model, effort, _) = live_picker::shown_model(self.catalog(spec.agent), &spec.model, &spec.effort);
        (model, if spec.effort.is_empty() { effort } else { spec.effort.clone() })
    }

    fn pick_message(&mut self, ctx: &Ctx, menu: Menu, pick: Pick) -> Result<Option<Action>> {
        match pick {
            Pick::Slash(name) => {
                if name == "approvals" {
                    self.composer().set("/approvals");
                    return self.input_command(ctx);
                }
                self.open_message_command(ctx, name)
            }
            Pick::Mention(role) => {
                let Kind::Mention { range, .. } = menu.kind else { unreachable!() };
                self.input.replace(range, &format!("@{role} "));
                Ok(None)
            }
            Pick::File(value) => {
                let Kind::Mention { range, .. } = menu.kind else { unreachable!() };
                let path = self.data.tracker.cwd.join(&value);
                let picked = (|| {
                    ensure!(images::outside_frag_data(&ctx.paths, &path), "protected path {}", path.display());
                    images::safe_source(&path)?;
                    if images::image_path(&path) {
                        self.add_image_path(ctx, &path)?;
                        self.input.replace(range, "");
                    } else {
                        let value = format!("./{value}");
                        let value = if value.contains(char::is_whitespace) { serde_json::to_string(&value)? } else { value };
                        self.input.replace(range, &format!("{value} "));
                    }
                    Ok(None)
                })();
                if picked.is_err() { self.update_message_menu(); }
                picked
            }
            Pick::Submit(command) => Ok(Some(Action::Command(command))),
            Pick::Preset(name) => {
                let roles = ctx.cfg.crew.preset(&name)?;
                Ok(Some(Action::Command(Command::Preset(name, roles))))
            }
            Pick::Role(role, action) => {
                match action {
                    RoleAction::Agent => self.open_picker(role, live_picker::Kind::Agent)?,
                    RoleAction::Model => self.open_picker(role, live_picker::Kind::Model)?,
                    RoleAction::Effort => self.open_picker(role, live_picker::Kind::Effort)?,
                    RoleAction::Toggle => {
                        let current = self.role_spec(role).is_ok();
                        self.message.menu = Some(Menu::choices(format!("{} role", role_name(role)), [true, false].map(|on|
                            Row::new(if on { "on" } else { "off" }, if current == on { "current" } else { "" }, Pick::Toggle(role, on))).into()));
                    }
                    RoleAction::Subagents => self.subagent_menu(ctx, role)?,
                }
                Ok(None)
            }
            Pick::Toggle(role, on) => {
                if on == self.role_spec(role).is_ok() { return Ok(None); }
                self.toggle_role(ctx, role)
            }
            Pick::Subagent(role, name) => {
                let mut spec = self.role_spec(role)?;
                let names = self.available_subagents(ctx, &spec);
                ensure!(names.contains(&name), "subagent is no longer available");
                let previous = spec.clone();
                spec.toggle_subagent(&name, &names);
                self.message.menu = Some(menu);
                Ok(Some(super::picked_role(role, spec, Some(&previous))))
            }
            Pick::Edit(edit) => {
                self.role_edit = Some((edit, Input::default()));
                Ok(None)
            }
        }
    }

    fn subagent_menu(&mut self, ctx: &Ctx, role: Role) -> Result<()> {
        let spec = self.role_spec(role)?;
        let names = self.available_subagents(ctx, &spec);
        self.message.menu = Some(Menu { kind: Kind::Subagents(role, names), index: 0 });
        Ok(())
    }

    fn image_room(&self) -> Result<()> {
        ensure!(self.message.images.len() < images::MAX_IMAGES, "attach at most 10 images");
        Ok(())
    }

    fn add_image_path(&mut self, ctx: &Ctx, path: &Path) -> Result<()> {
        self.image_room()?;
        self.message.images.push(images::from_path(&ctx.paths, &self.sid, path)?);
        Ok(())
    }

    pub(super) fn paste_image_path(&mut self, ctx: &Ctx, text: &str) -> Result<bool> {
        let value = text.trim();
        let value = value.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))).unwrap_or(value);
        if value.contains(['\n', '\r', '\0']) || !images::image_path(Path::new(value)) || value.starts_with("https://")
            || value.starts_with("http://")
        {
            return Ok(false);
        }
        let explicit = value.starts_with('/') || value.starts_with("~/");
        let joined = value.strip_prefix("~/").map_or_else(|| self.data.tracker.cwd.join(value), |path| ctx.paths.home.join(path));
        let path: std::path::PathBuf = joined.components().filter(|c| !matches!(c, std::path::Component::CurDir)).collect();
        ensure!(images::outside_frag_data(&ctx.paths, &path), "protected path {}", path.display());
        images::safe_source(&path)?;
        if !explicit && !std::fs::exists(&path)? { return Ok(false); }
        self.add_image_path(ctx, &path)?;
        self.message.menu = None;
        Ok(true)
    }

    pub(in crate::tui) fn poll_message(&mut self, ctx: &Ctx) -> Result<bool> {
        let mut busy = false;
        if let Some(Menu { kind: Kind::Mention { search, .. }, .. }) = &mut self.message.menu {
            busy = search.busy();
            search.poll();
            search.matches.retain(|entry| images::outside_frag_data(&ctx.paths, &self.data.tracker.cwd.join(&entry.value)));
        }
        if let Some(job) = &self.message.clipboard {
            let bytes = match job.poll() {
                Ok(bytes) => bytes,
                Err(TryRecvError::Empty) => return Ok(true),
                Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("clipboard reader stopped")),
            };
            self.message.clipboard = None;
            if self.read_only() || self.answer.is_some() || self.question_command.is_some() {
                return Ok(busy);
            }
            self.image_room()?;
            self.message.images.push(images::store(&ctx.paths, &self.sid, &bytes?)?);
            self.message.menu = None;
            busy = true;
        }
        Ok(busy)
    }

    pub(in crate::tui) fn image_labels(&self) -> String {
        self.message.images.iter().enumerate().map(|(i, draft)|
            format!(" [image {} · {}x{}]", i + 1, draft.image.width, draft.image.height)).collect()
    }

    pub(super) fn message_card(&self, width: usize, cap: usize) -> Option<super::CardView> {
        let menu = self.message.menu.as_ref()?;
        let (mut title, rows) = menu.rows(self);
        let selected = menu.index.min(rows.len().saturating_sub(1));
        let first = selected.saturating_sub(cap.saturating_sub(1));
        if rows.len() > cap { title.push_str(&format!(" · {}/{}", selected + 1, rows.len())); }
        let mut lines = rows.iter().enumerate().skip(first).take(cap).map(|(i, row)| {
            let marker = if i == selected { "› " } else { "  " };
            let style = if i == selected { theme::selected() } else { theme::plain() };
            let line = Line::from(vec![Span::styled(format!("{marker}{}", row.label), style),
                Span::styled(if row.hint.is_empty() { String::new() } else { format!("  {}", row.hint) }, theme::dim())]);
            ui::wrap_line(&line, width).into_iter().next().unwrap_or_default()
        }).collect::<Vec<_>>();
        if lines.is_empty() {
            let loading = matches!(&menu.kind, Kind::Mention { search, .. } if search.busy());
            lines.push(Line::styled(if loading { "Searching…" } else { "No matches" }, theme::dim()));
        }
        Some((title, String::new(), theme::accent(), lines, None))
    }
}

impl Menu {
    fn choices(title: String, rows: Vec<Row>) -> Self {
        let index = rows.iter().position(|row| row.hint == "current").unwrap_or(0);
        Self { kind: Kind::Choices { title, rows }, index }
    }

    fn rows(&self, console: &Console) -> (String, Vec<Row>) {
        match &self.kind {
            Kind::Slash => {
                let data = &console.data;
                let query = console.active_input().trim_start().trim_start_matches('/');
                let role = Role::ALL[console.role_index];
                let spec = console.role_spec(role).ok();
                let (model, effort) = spec.as_ref().map_or_else(|| ("off".into(), "off".into()), |spec| console.shown_role_pick(spec));
                let commands = [
                    ("changes", "Track changes", data.row.changes.clone()),
                    ("approvals", "Approve edits", data.row.approvals.clone()),
                    ("questions", "Handle ambiguity", data.runtime.config.questions.to_string()),
                    ("routing", "Route tasks", data.runtime.routing.to_string()),
                    ("preset", "Apply role preset", data.row.preset.clone()),
                    ("agent", "Select role agent", spec.as_ref().map_or("off", |spec| spec.agent.name()).into()),
                    ("model", "Select role model", model),
                    ("effort", "Select role effort", effort),
                    ("role", "Enable or disable role", if spec.is_some() { "on" } else { "off" }.into()),
                    ("subagents", "Toggle shared subagents", spec.as_ref().map_or_else(|| "off".into(), |spec|
                        if spec.subagents.is_empty() { "all".into() } else if spec.subagents == [crate::crew::config::NO_SUBAGENTS] {
                            "off".into()
                        } else { spec.subagents.len().to_string() })),
                    ("rename", "Rename session", data.title.clone()),
                    ("pause", "Pause crew", data.row.status.clone()),
                    ("resume", "Resume crew", data.row.status.clone()),
                    ("stop", "Stop crew", data.row.status.clone()),
                    ("steer", "Send direction", data.row.status.clone()),
                    ("fix", "Request a fix", format!("{} proposed", data.tasks.iter().filter(|task| task.status == TaskStatus::Proposed).count())),
                    ("undo", "Undo task changes", "choose task".into()),
                ];
                ("Commands".into(), commands.into_iter().filter(|(name, ..)| name.starts_with(query))
                    .map(|(name, desc, value)| Row::new(format!("/{name}"), format!("{desc} · {value}"), Pick::Slash(name))).collect())
            }
            Kind::Mention { range, query, search } => {
                let roles = Role::ALL.into_iter().filter(|role| console.data.row.roles.get(role).is_some_and(Option::is_some)
                    && role.to_string().starts_with(query)).map(|role| Row::new(format!("@{role}"),
                        if range.start == 0 { "address role" } else { "mention role" }, Pick::Mention(role)));
                let files = search.matches.iter().map(|file| Row::new(&file.value,
                    if images::image_path(Path::new(&file.value)) { "attach image" } else { "file" }, Pick::File(file.value.clone())));
                ("Roles and files".into(), roles.chain(files).collect())
            }
            Kind::Subagents(role, names) => {
                let spec = console.role_spec(*role).ok();
                (format!("Subagents for {}", role_name(*role)), names.iter().map(|name|
                    Row::new(name, if spec.as_ref().is_some_and(|spec| spec.allows_subagent(name)) { "on" } else { "off" },
                        Pick::Subagent(*role, name.clone()))).collect())
            }
            Kind::Choices { title, rows } => (title.clone(), rows.iter().map(|row|
                Row::new(&row.label, &row.hint, row.pick.clone())).collect()),
        }
    }
}

fn clipboard(cancelled: &AtomicBool) -> Result<Vec<u8>> {
    clipboard_with("wl-paste", "xclip", Instant::now() + Duration::from_secs(2), cancelled)
}

fn clipboard_output(program: &str, args: &[&str], max: usize, deadline: Instant, cancelled: &AtomicBool) -> Result<Option<Vec<u8>>> {
    let mut command = process::Command::new(program);
    match crate::query_child::QueryChild::output_with_limit(command.args(args), &[], deadline, Some(cancelled), Some(max)) {
        Ok(result) => Ok(result.status.success().then_some(result.stdout)),
        Err(error) => match error.kind() {
            std::io::ErrorKind::TimedOut => anyhow::bail!("clipboard reader timed out"),
            std::io::ErrorKind::InvalidData => anyhow::bail!("image exceeds 5 MB"),
            std::io::ErrorKind::Interrupted => anyhow::bail!("clipboard paste cancelled"),
            _ => Ok(None),
        },
    }
}

fn clipboard_with(wl_paste: &str, xclip: &str, deadline: Instant, cancelled: &AtomicBool) -> Result<Vec<u8>> {
    let types = ["image/png", "image/jpeg", "image/webp", "image/gif"];
    for (program, list, is_wl) in [
        (wl_paste, &["--list-types"][..], true),
        (xclip, &["-selection", "clipboard", "-t", "TARGETS", "-o"][..], false),
    ] {
        if let Some(offered) = clipboard_output(program, list, 16_384, deadline, cancelled)?
            && let Some(mime) = types.iter().find(|mime| String::from_utf8_lossy(&offered).lines().any(|line| line.trim() == **mime))
        {
            let args = if is_wl { vec!["--no-newline", "--type", mime] }
                else { vec!["-selection", "clipboard", "-t", mime, "-o"] };
            if let Some(bytes) = clipboard_output(program, &args, images::MAX_BYTES + 1, deadline, cancelled)? {
                return Ok(bytes);
            }
        }
    }
    if cfg!(target_os = "macos") {
        if let Some(bytes) = clipboard_output("pngpaste", &["-"], images::MAX_BYTES + 1, deadline, cancelled)? {
            return Ok(bytes);
        }
        let script = "ObjC.import('AppKit'); const p = $.NSPasteboard.generalPasteboard; for (const t of ['public.png','public.jpeg','public.webp','com.compuserve.gif']) { const d = p.dataForType(t); if (!d.isNil()) { $.NSFileHandle.fileHandleWithStandardOutput.writeData(d); break; } }";
        if let Some(bytes) = clipboard_output("osascript", &["-l", "JavaScript", "-e", script], images::MAX_BYTES + 1, deadline, cancelled)?
            && !bytes.is_empty()
        {
            return Ok(bytes);
        }
    }
    anyhow::bail!("no supported clipboard image (PNG, JPEG, WebP or GIF, up to 5 MB)")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn write_script(path: &Path, body: &str) -> Result<()> {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n"))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    #[test]
    fn clipboard_timeout_stops_before_fallback_and_reaps_helper() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let helper = dir.path().join("helper");
        let second_called = dir.path().join("second");
        let first = dir.path().join("wl-paste");
        let second = dir.path().join("xclip");
        write_script(&first, &format!("sleep 30 & echo $! > '{}'; wait", helper.display()))?;
        write_script(&second, &format!("touch '{}'; exit 1", second_called.display()))?;

        let cancelled = AtomicBool::new(false);
        let start = Instant::now();
        let error = clipboard_with(
            first.to_str().unwrap(),
            second.to_str().unwrap(),
            start + Duration::from_millis(350),
            &cancelled,
        ).unwrap_err();

        assert!(error.to_string().contains("timed out"), "{error:#}");
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(!second_called.exists());
        let pid = std::fs::read_to_string(&helper)?;
        crate::query_child::tests::assert_process_stopped(pid.trim());
        Ok(())
    }

    #[test]
    fn clipboard_oversized_image_stops_immediately_without_fallback() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let second_called = dir.path().join("second");
        let first = dir.path().join("wl-paste");
        let second = dir.path().join("xclip");
        write_script(&first, "if [ \"$1\" = \"--list-types\" ]; then printf 'image/png\\n'; exit 0; fi\nhead -c 5300000 /dev/zero")?;
        write_script(&second, &format!("touch '{}'; exit 1", second_called.display()))?;

        let cancelled = AtomicBool::new(false);
        let error = clipboard_with(
            first.to_str().unwrap(),
            second.to_str().unwrap(),
            Instant::now() + Duration::from_secs(3),
            &cancelled,
        ).unwrap_err();

        assert!(error.to_string().contains("exceeds 5 MB"), "{error:#}");
        assert!(!second_called.exists());
        Ok(())
    }
}
