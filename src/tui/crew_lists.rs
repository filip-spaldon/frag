//! The lists above the line, each opened by its command: the agents or roles, their context, the limits, the tasks that wait,
//! what comes by itself, the changed files, the earlier side questions. The conversation stays in sight behind them.

use super::*;
use super::super::crew_chosen::Chosen;
use super::super::crew_list::{self, MARK, Row};
use super::super::crew_roles::{Col, Entry, Values, What};
use crate::config::Config;
use unicode_width::UnicodeWidthStr;

/// `/usage`: the limits of the agents that are turned on.
pub(super) struct Limits {
    pub agents: Vec<AgentKind>,
    pub sel: Chosen,
}

impl Limits {
    pub fn names(&self) -> Vec<String> { self.agents.iter().map(|agent| agent.name().to_owned()).collect() }

    fn rows(&mut self, live: &Live, width: usize) -> (Vec<Row>, usize) {
        let names = self.names();
        let sel = self.sel.shown(&names);
        let now = now_ms();
        let titles = names.iter().map(|name| name.len()).max().unwrap_or(0) + 2;
        // The two that count for all of an agent's work come first. What else there is stands in the statistics.
        let known: Vec<_> = self.agents.iter().map(|agent| { let mut quota = ui::live_quota(live, *agent); quota.limits.truncate(2); quota }).collect();
        // Numbers of before the last request, which failed, say how old they are.
        let old: Vec<Option<String>> = self.agents.iter().zip(&known).map(|(agent, quota)| quota.status.as_ref().filter(|_| !quota.limits.is_empty()).map(|_| format!("{} old", live.window_age(*agent)))).collect();
        let windows = || known.iter().flat_map(|quota| &quota.limits);
        let until = |window: &crate::usage::QuotaWindow, short: bool| {
            let at = crate::usage::format_until(window.resets_at_ms, now);
            if short || at.is_empty() { at } else { format!("until {at}") }
        };
        let labels = windows().map(|window| limit_label(&window.label).width()).max().unwrap_or(0) + 1;
        let part = |short| labels + 10 + 5 + 2 + windows().map(|window| until(window, short).width()).chain(old.iter().flatten().map(|text| text.width())).max().unwrap_or(0);
        // Two beside each other, else one below the other.
        let pair = MARK + titles + 2 * part(false) + 3 < width;
        let short = !pair && MARK + titles + part(false) >= width;
        let part = part(short);
        let mut rows = Vec::new();
        for (at, ((agent, quota), old)) in self.agents.iter().zip(&known).zip(&old).enumerate() {
            let head = || Span::styled(format!("{:<titles$}", agent.name()), crew_list::name(at == sel, theme::agent(*agent)));
            if quota.limits.is_empty() {
                let why = quota.status.as_deref().unwrap_or("no limits known");
                let why = ui::head_fit(why, width.saturating_sub(MARK + titles + 1));
                rows.push(Row::of(at, vec![head(), Span::styled(why, dim())]));
                continue;
            }
            for (n, line) in quota.limits.chunks(if pair { 2 } else { 1 }).enumerate() {
                let first = n == 0;
                let mut spans = vec![if first { head() } else { Span::raw(" ".repeat(titles)) }];
                for (n, window) in line.iter().enumerate() {
                    if n > 0 { spans.push(Span::raw("   ")); }
                    spans.push(Span::styled(format!("{:<labels$}", limit_label(&window.label)), dim()));
                    spans.extend(ui::quota_bar(window.percent, window.percent, 10));
                    spans.push(Span::styled(format!("{:>4}%", (window.percent * 100.0).round() as u64), theme::quota(window.percent)));
                    let (text, style) = match old { Some(old) if first && n == 0 => (old.clone(), warn()), _ => (until(window, short), dim()) };
                    let gap = " ".repeat(part.saturating_sub(labels + 10 + 5 + 2 + text.width()));
                    spans.extend([Span::raw("  "), Span::styled(text, style), Span::raw(gap)]);
                }
                rows.push(Row::of(at, spans));
            }
        }
        (rows, sel)
    }
}

/// `Session (5h)` is `5h`; what has no such length keeps its name.
fn limit_label(label: &str) -> String {
    label.split_once('(').and_then(|(_, rest)| rest.split_once(')')).map_or(label, |(length, _)| length).to_lowercase()
}

/// A list as it is drawn: its lines, where a click counts, and the cursor of a name that is typed.
#[derive(Default)]
pub(super) struct Drawn {
    pub lines: Vec<Line<'static>>,
    /// The line, the columns in it (none: all of it) and what is there.
    pub hits: Vec<(usize, Option<Range<usize>>, Target)>,
    pub cursor: Option<usize>,
}

impl Drawn {
    /// `place`: the number of an entry, `name`: what tells it apart from the others.
    fn of(rows: &[Row], sel: usize, about: &str, (width, max): (usize, usize), place: impl Fn(usize) -> usize, name: impl Fn(usize) -> String) -> Self {
        let list = crew_list::list(rows, sel, about, width, max);
        let mut hits = Vec::new();
        for (y, row) in rows.iter().skip(list.first).take(list.rows).enumerate() {
            let at = row.at;
            hits.push((y, None, Target::Row(place(at), name(at))));
            hits.extend(row.cells.iter().map(|(cells, place)| (y, Some(cells.start + MARK..cells.end + MARK), Target::Row(*place, format!("{} {place}", name(at))))));
        }
        Self { lines: list.lines, hits, cursor: None }
    }
}

pub(super) fn draw(window: &mut CrewWindow, (paths, cfg, live): (&Paths, &Config, &Live), width: usize, max: usize) -> Drawn {
    let all = window.roles();
    let CrewWindow { page, view, post, .. } = window;
    let named = |kind: &'static str, names: Vec<String>| move |at: usize| format!("{kind} {}", names[at]);
    let same = |at: usize| at;
    match page {
        Page::Context(context) => {
            let (rows, sel) = context.rows(view, post.pending(), width);
            Drawn::of(&rows, sel, "context", (width, max), same, named("context", crew_context::names(view)))
        }
        Page::Later(later) => {
            let (rows, sel) = later.rows(view, width);
            Drawn::of(&rows, sel, crew_later::about(view, width), (width, max), same, named("later", crew_later::names(view)))
        }
        Page::Next(chosen) => {
            let (rows, sel, about) = crew_next::rows(view, post.pending(), chosen, width);
            Drawn::of(&rows, sel, &about, (width, max), same, named("next", crew_next::names(view, post.pending())))
        }
        Page::Usage(limits) => {
            let (rows, sel) = limits.rows(live, width);
            Drawn::of(&rows, sel, if live.refreshing(&limits.agents) { "limits · asking the agents…" } else { "limits · live" }, (width, max), same, named("usage", limits.names()))
        }
        Page::Changes(changes, _) => {
            let project = changes.project();
            let (rows, sel) = changes.rows(|path| CrewWindow::path(&project, paths, path), width);
            Drawn::of(&rows, sel, &changes.about(), (width, max), same, named("changes", changes.names()))
        }
        Page::Aside(aside) => {
            let (rows, sel) = aside.rows(width);
            let about = if rows.is_empty() { "btw · no conversations yet" } else { "btw" };
            Drawn::of(&rows, sel, about, (width, max), same, named("btw", aside.names()))
        }
        Page::Roles(Roles { name: Some(form), .. }) => {
            let room = width.saturating_sub(MARK + 1);
            let (mut line, cursor) = form.input.line(Line::styled(format!("{} ", form.label()), bold()), room, theme::plain(), true);
            line.spans.insert(0, Span::raw("   "));
            let problem = Line::styled(format!("   {}", ui::head_fit(&form.problem().unwrap_or_default(), room)), if form.input.text().is_empty() { dim() } else { theme::err() });
            Drawn { lines: vec![line, problem].into_iter().take(max).collect(), hits: Vec::new(), cursor: cursor.map(|at| at + MARK) }
        }
        Page::Roles(roles) => {
            let solo = view.def.solo;
            let entries = crew_roles::entries(view, &all);
            let names = crew_roles::entry_names(&entries);
            if let Some((values, entry)) = roles.values.as_mut().and_then(|values| { let entry = entries.iter().find(|entry| entry.name == values.name)?; Some((values, entry)) }) {
                let what = match values.what { What::More => "more", What::Value(field) => crew_roles::label(field) };
                let title = format!("{} · {what}", entry.title);
                let found = choices(values, entry, live, &cfg.enabled_agents());
                values.none = found.is_err();
                return match found {
                    Err(why) => Drawn { lines: vec![crew_list::about(&format!("{title} · {why}"), width)].into_iter().take(max).collect(), ..Drawn::default() },
                    Ok((all, now)) => {
                        let at = values.sel.as_mut().map_or(now, |sel| sel.shown(&value_names(&all)));
                        let items: Vec<_> = all.iter().map(|(value, about)| (shown_choice(value).to_owned(), about.as_str(), key())).collect();
                        let (mut lines, first) = pick_lines(&items, at, true, width, max.saturating_sub(1).max(1).min(max));
                        let hits = (0..lines.len()).map(|y| (y, None, Target::Row(first + y, format!("value {title} {}", items[first + y].0)))).collect();
                        if max > lines.len() { lines.push(crew_list::about(&title, width)); }
                        Drawn { lines, hits, cursor: None }
                    }
                };
            }
            let sel = roles.sel.shown(&names);
            // Another window made Solo of the crew, or a crew of it.
            if !Col::all(solo).contains(&roles.col) { roles.col = Col::default(); }
            let rows = crew_roles::list(&entries, solo, sel, roles.col, width, &|def| shown_spec(live.models(def.agent), &def.model, &def.effort));
            let about = if solo { "agents of this session" } else { "roles of this crew" };
            Drawn::of(&rows, sel, about, (width, max), |at| crew_roles::place(at, None), named("roles", names))
        }
        Page::Talk | Page::Detail(..) => Drawn::default(),
    }
}

fn value_names(all: &[Choice]) -> Vec<String> { all.iter().map(|(value, _)| value.clone()).collect() }

/// What a list of values offers, and the row in use. An error: why there is none.
fn choices(values: &Values, entry: &Entry, live: &Live, agents: &[AgentKind]) -> std::result::Result<(Vec<Choice>, usize), String> {
    match values.what {
        What::More => {
            let form = RoleForm::new(String::new(), entry.name.clone(), entry.def.clone());
            Ok((crew_roles::more(&entry.name, &entry.def).into_iter().map(|field| (crew_roles::label(field).into(), form.value(field, live.models(entry.def.agent)))).collect(), 0))
        }
        What::Value(field @ (Field::Model | Field::Effort)) => spec_choices(&entry.def, field == Field::Effort, live),
        What::Value(field) => {
            let options = role_form::options(&entry.def, field, agents);
            let now = options.iter().position(|(_, role)| *role == entry.def).unwrap_or(0);
            Ok((options.into_iter().enumerate().map(|(at, (value, _))| (value, if at == now { "in use".into() } else { String::new() })).collect(), now))
        }
    }
}

impl CrewWindow {
    /// The page is a list above the line: the conversation stays in sight.
    pub(super) fn listing(&self) -> bool {
        match &self.page {
            Page::Talk | Page::Detail(..) => false,
            Page::Aside(aside) => aside.listing,
            Page::Changes(changes, _) => changes.diff.is_none(),
            Page::Roles(roles) => roles.form.is_none(),
            Page::Context(_) | Page::Later(_) | Page::Next(_) | Page::Usage(_) => true,
        }
    }

    /// What is chosen, so that a press on a key in the hints is void once it would mean another entry.
    pub(in crate::tui) fn chosen_entry(&self) -> String {
        let name = |chosen: &Chosen| chosen.name().unwrap_or_default().to_owned();
        match &self.page {
            Page::Context(context) => name(&context.sel),
            Page::Later(later) => name(&later.sel),
            Page::Next(chosen) => name(chosen),
            Page::Usage(limits) => name(&limits.sel),
            Page::Changes(changes, _) => name(&changes.sel),
            Page::Roles(roles) => format!("{} {}", name(&roles.sel), roles.values.as_ref().and_then(|values| values.sel.as_ref()).map(name).unwrap_or_default()),
            Page::Talk | Page::Detail(..) | Page::Aside(_) => String::new(),
        }
    }

    pub(super) fn entries(&self) -> Vec<Entry> { crew_roles::entries(&self.view, &self.roles()) }

    /// The agents whose limits the list of `/usage` shows.
    pub(in crate::tui) fn limits(&self) -> &[AgentKind] { if let Page::Usage(limits) = &self.page { &limits.agents } else { &[] } }

    /// The keys of the list of roles or agents, but for those every list has.
    pub(super) fn roles_hints(&self, roles: &Roles, width: usize) -> Vec<(String, &'static str, u8)> {
        let hint = |name: &str, what, rank| (name.to_owned(), what, rank);
        if roles.name.is_some() { return vec![hint("enter", "Save", 0), hint("esc", "Back", 0)]; }
        if let Some(values) = &roles.values {
            if values.none { return vec![hint("esc", "Back", 0)]; }
            return vec![hint("enter", if values.what == What::More { "Change" } else { "Choose" }, 0), hint("↑↓", "Select", 1), hint("esc", "Back", 0)];
        }
        let entries = self.entries();
        let now = roles.sel.now(&crew_roles::entry_names(&entries)).map(|at| &entries[at]);
        let mut keys = Vec::new();
        if let Some(entry) = now {
            // The only agent helps itself, so there is nobody to change places with.
            if entry.on && !(roles.col == Col::Lead && entry.def.agent == entries[0].def.agent) {
                // On a phone the value itself says what changes.
                let enter = match roles.col { Col::Agent | Col::Model | Col::Effort if width < 58 => "Change", col => col.enter() };
                keys.push(hint("enter", enter, 0));
            }
            if entry.on { keys.push(hint("←→", "Value", 1)); }
            if !self.view.def.solo && !entry.leads { keys.push(hint("x", if entry.on { "Turn off" } else { "Turn on" }, 0)); }
        }
        if !self.view.def.solo { keys.push(hint("s", "Save as a preset", 2)); }
        keys.extend([hint("↑↓", "Move", 3), hint("esc", "Back", 0)]);
        keys
    }
}

impl App {
    /// The keys of the lists that only have rows.
    pub(super) fn row_key(&mut self, k: KeyEvent) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let plain = k.modifiers.is_empty();
        match k.code {
            KeyCode::Esc => { window.page = Page::Talk; return; }
            KeyCode::Up | KeyCode::Down if !k.modifiers.contains(KeyModifiers::SHIFT) => return window.scroll(k.code == KeyCode::Down, 1),
            _ => {}
        }
        // Not twice while the crew has not done it yet.
        let new = |window: &CrewWindow, command: &Command| !window.post.pending().any(|sent| sent == command);
        match &mut window.page {
            Page::Context(context) if k.code == KeyCode::Enter => {
                let mut names = crew_context::names(&window.view);
                if let Some(at) = context.sel.now(&names) { self.send_crew(Some(Command::MakeRoom { role: names.swap_remove(at) })); }
            }
            Page::Later(later) if plain && k.code == KeyCode::Char('x') => {
                if let Some(command) = later.remove(&window.view).filter(|command| new(window, command)) { self.send_crew(Some(command)); }
            }
            Page::Next(chosen) => {
                let names = crew_next::names(&window.view, window.post.pending());
                let Some(id) = chosen.now(&names).and_then(|at| names[at].parse().ok()) else { return };
                let key = match k.code {
                    KeyCode::Enter => {
                        window.open_item(Item::Next(id));
                        window.from_next = true;
                        return;
                    }
                    KeyCode::Char('a') if plain => crew_next::Key::Add,
                    KeyCode::Char('x') if plain => crew_next::Key::Drop,
                    KeyCode::Up => crew_next::Key::Up,
                    KeyCode::Down => crew_next::Key::Down,
                    _ => return,
                };
                self.send_crew(Some(crew_next::change(id, key)));
            }
            Page::Usage(limits) => match k.code {
                KeyCode::Enter => if let Some(agent) = limits.sel.now(&limits.names()).map(|at| limits.agents[at]) {
                    let mut form = UsageForm::new(&self.ctx);
                    form.tab = UsageTab::Agent(agent);
                    self.dialog = Some(Dialog::Usage(Box::new(form)));
                },
                KeyCode::Char('r') if plain => {
                    let asks = self.live.hurry_quota(&limits.agents);
                    self.info(if asks { "refreshing live quotas…" } else { "quotas are asked at most every 5 minutes" });
                }
                _ => {}
            },
            _ => {}
        }
    }

    pub(super) fn roles_key(&mut self, k: KeyEvent) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let (rows, entries) = (window.roles(), window.entries());
        let (solo, lead) = (window.view.def.solo, entries.first().map(|entry| entry.def.agent));
        let Page::Roles(roles) = &mut window.page else { return };
        // Another window turned the session into a crew or into Solo, gave Solo another agent or took the role away.
        let gone = |values: &Values| values.solo != solo || solo && values.lead != lead || !entries.iter().any(|entry| entry.name == values.name && entry.on);
        // What was written for a role stays until it is saved: that says what changed.
        if roles.form.is_none() && roles.values.as_ref().is_some_and(gone) || solo && (roles.form.is_some() || roles.name.is_some()) {
            (roles.values, roles.form, roles.name) = (None, None, None);
            return self.error("this session changed meanwhile: look, then choose again".to_owned());
        }
        if let Some(form) = &mut roles.form {
            match k.code {
                KeyCode::Esc => roles.form = None,
                // With `alt` or `shift` it is a line break in the job.
                KeyCode::Enter if k.modifiers.is_empty() => {
                    let (name, role) = (form.role.clone(), form.result());
                    // Another window changed it meanwhile: this would take that back.
                    if rows.iter().find(|row| row.name == name).is_none_or(|row| form.original.as_ref() != Some(row.wanted().0) || !row.wanted().1) {
                        form.error = Some("this role changed meanwhile: esc, then open it again".into());
                        return;
                    }
                    if let Err(error) = crew_roles::check(&window.view, &rows, &name, Some(&role)) {
                        form.error = Some(format!("{error:#}"));
                        return;
                    }
                    roles.form = None;
                    let same = rows.iter().any(|row| row.name == name && row.wanted() == (&role, true));
                    if !same { self.send_crew(Some(Command::SetRole { name, role: Some(role) })); }
                }
                _ => form.key(k, &self.ctx.cfg.enabled_agents(), self.live.models(form.agent())),
            }
            return;
        }
        if let Some(form) = &mut roles.name {
            match k.code {
                KeyCode::Esc => roles.name = None,
                KeyCode::Enter if form.problem().is_none() => {
                    let (name, def) = (form.input.text().to_owned(), crew_roles::wanted(&window.view, &rows));
                    roles.name = None;
                    match self.add_crew(&name, |_| Ok(def)) {
                        Ok(()) => self.info(format!("saved the preset {name}: ←→ on the Crew row of a new session chooses it")),
                        Err(error) => self.error(format!("{error:#}")),
                    }
                }
                _ => _ = form.input.key_line(k),
            }
            return;
        }
        if roles.values.is_some() { return self.values_key(k, &rows, &entries); }
        if !Col::all(solo).contains(&roles.col) { roles.col = Col::default(); }
        let entry = roles.sel.now(&crew_roles::entry_names(&entries)).map(|at| &entries[at]);
        match k.code {
            KeyCode::Esc => window.page = Page::Talk,
            KeyCode::Up | KeyCode::Down => window.scroll(k.code == KeyCode::Down, 1),
            KeyCode::Left | KeyCode::Right => roles.col = roles.col.step(solo, k.code == KeyCode::Right),
            KeyCode::Char('s') if !solo && k.modifiers.is_empty() => roles.name = Some(Box::new(NameForm::new(NewName::Preset, CrewDef::names(&self.ctx.cfg)))),
            KeyCode::Char('x') if !solo && k.modifiers.is_empty() && let Some(entry) = entry => self.turn_role(&rows, entry),
            KeyCode::Enter if let Some(entry) = entry => {
                if !entry.on { return self.turn_role(&rows, entry); }
                let what = match roles.col {
                    Col::Lead => {
                        // Another agent changes places with the one that was there: the session does that itself.
                        let was = crew_roles::wanted(&window.view, &rows);
                        let Some(first) = was.roles.get(COORDINATOR).filter(|first| first.agent != entry.def.agent) else { return };
                        let role = RoleDef { agent: entry.def.agent, model: entry.def.model.clone(), effort: entry.def.effort.clone(), ..first.clone() };
                        let role = was.solo_with(COORDINATOR, role).roles.remove(COORDINATOR);
                        roles.sel = Chosen::default();
                        return self.send_crew(Some(Command::SetRole { name: COORDINATOR.into(), role }));
                    }
                    Col::Agent => What::Value(Field::Agent),
                    Col::Model => What::Value(Field::Model),
                    Col::Effort => What::Value(Field::Effort),
                    Col::More => What::More,
                };
                roles.values = Some(Values { what, name: entry.name.clone(), sel: None, none: false, solo, lead });
                if matches!(roles.col, Col::Model | Col::Effort) { self.live.retry_models_of(&[entry.def.agent]); }
            }
            _ => {}
        }
    }

    /// Turns a role off, or on again.
    fn turn_role(&mut self, rows: &[crew_roles::Row], entry: &Entry) {
        let Screen::Crew(window) = &self.screen else { return };
        let role = (!entry.on).then(|| entry.def.clone());
        match crew_roles::check(&window.view, rows, &entry.name, role.as_ref()) {
            _ if entry.leads => self.error("you talk to the Coordinator: it can change, but not be turned off"),
            Err(error) => self.error(format!("{error:#}")),
            Ok(()) => self.send_crew(Some(Command::SetRole { name: entry.name.clone(), role })),
        }
    }

    /// The keys of the list of values that is open over the roles.
    fn values_key(&mut self, k: KeyEvent, rows: &[crew_roles::Row], entries: &[Entry]) {
        let agents = self.ctx.cfg.enabled_agents();
        let Screen::Crew(window) = &mut self.screen else { return };
        let Page::Roles(roles) = &mut window.page else { return };
        let Some(mut values) = roles.values.take() else { return };
        let Some(entry) = entries.iter().find(|entry| entry.name == values.name) else { return };
        let found = choices(&values, entry, &self.live, &agents);
        // None: it has gone since the list was drawn.
        let at = found.as_ref().ok().and_then(|(all, now)| values.sel.as_ref().map_or(Some(*now), |sel| sel.now(&value_names(all))).filter(|at| *at < all.len()));
        match (k.code, found) {
            (KeyCode::Esc, _) => roles.values = values.back(&entry.def),
            (KeyCode::Up | KeyCode::Down, Ok((all, now))) => {
                let names = value_names(&all);
                values.sel.get_or_insert_with(|| Chosen::named(names.get(now).map_or("", String::as_str))).step(&names, k.code == KeyCode::Down);
                roles.values = Some(values);
            }
            (KeyCode::Enter, Ok((all, _))) if let Some(at) = at => match values.what {
                What::More => {
                    let field = crew_roles::more(&entry.name, &entry.def)[at];
                    if field == Field::Job {
                        let mut form = RoleForm::new(format!("{} (only this one)", window.view.name), entry.name.clone(), entry.def.clone());
                        form.field = field;
                        (values.sel, roles.form) = (Some(Chosen::named(&all[at].0)), Some(Box::new(form)));
                    } else { (values.what, values.sel) = (What::Value(field), None); }
                    roles.values = Some(values);
                }
                What::Value(field @ (Field::Model | Field::Effort)) => {
                    let value = shown_choice(&all[at].0).to_owned();
                    self.change_spec(&entry.name, field == Field::Effort, value, None);
                }
                What::Value(field) => {
                    let role = role_form::options(&entry.def, field, &agents).swap_remove(at).1;
                    if let Err(error) = crew_roles::check(&window.view, rows, &entry.name, Some(&role)) {
                        values.sel = Some(Chosen::named(&all[at].0));
                        roles.values = Some(values);
                        return self.error(format!("{error:#}"));
                    }
                    roles.values = values.back(&entry.def);
                    if role != entry.def { self.send_crew(Some(Command::SetRole { name: entry.name.clone(), role: Some(role) })); }
                }
            },
            _ => roles.values = Some(values),
        }
    }

    /// A click in a list: the first chooses, one on what is chosen opens it.
    pub(super) fn click_list(&mut self, at: usize) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let entries = window.entries();
        let CrewWindow { page, view, post, .. } = &mut **window;
        let again = match page {
            Page::Changes(changes, _) => { let names = changes.names(); changes.sel.click(&names, at) }
            // Those have nothing behind them: they are opened at once.
            Page::Aside(aside) => { aside.index = at; true }
            Page::Context(context) => context.sel.click(&crew_context::names(view), at),
            Page::Next(chosen) => chosen.click(&crew_next::names(view, post.pending()), at),
            Page::Usage(limits) => { let names = limits.names(); limits.sel.click(&names, at) }
            Page::Later(later) => { later.sel.click(&crew_later::names(view), at); false }
            Page::Roles(Roles { values: Some(values), .. }) => {
                let Some(entry) = entries.iter().find(|entry| entry.name == values.name) else { return };
                let Ok((all, now)) = choices(values, entry, &self.live, &self.ctx.cfg.enabled_agents()) else { return };
                let names = value_names(&all);
                values.sel.get_or_insert_with(|| Chosen::named(names.get(now).map_or("", String::as_str))).click(&names, at)
            }
            Page::Roles(roles) if roles.name.is_none() => {
                let (at, col) = crew_roles::placed(at);
                let same = roles.sel.click(&crew_roles::entry_names(&entries), at);
                same && col.is_none_or(|col| std::mem::replace(&mut roles.col, col) == col) || { roles.col = col.unwrap_or(roles.col); false }
            }
            _ => false,
        };
        // It opens what was clicked and nothing else: an enter would mean what waits for one.
        if again { self.open_list_entry(); }
    }

    fn open_list_entry(&mut self) {
        let Screen::Crew(window) = &self.screen else { return };
        let enter = KeyEvent::from(KeyCode::Enter);
        match window.page {
            Page::Changes(..) => self.changes_key(enter),
            Page::Aside(_) => self.aside_key(enter),
            Page::Roles(_) => self.roles_key(enter),
            _ => self.row_key(enter),
        }
    }
}
