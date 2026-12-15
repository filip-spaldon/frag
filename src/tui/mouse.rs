//! Each frame records controls in paint order. Only the top layer receives input.
use super::console::{Pointer, Pane};
use super::{app::{App, Dialog, Screen, View}, theme};
use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{layout::{Position, Rect}, text::Line};
use std::{cell::RefCell, time::{Duration, Instant}};

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Target {
    Key(KeyEvent),
    Help,
    Status,
    Console(Pointer),
    Scroll(Pane),
    Row(usize, String),
    View(View),
    Settings(usize),
    Text(usize),
    New(super::crew_new::Field, super::crew_new::Click),
    Pick((String, String)),
    Step(Option<KeyCode>, Option<KeyCode>),
    Wheel,
    Cycle(usize, usize),
}

#[derive(Clone, PartialEq, Eq)]
struct Hit {
    rect: Rect,
    target: Target,
}

// Widgets can be rendered by themselves in previews. Collect only inside ui::draw.
thread_local! {
    static FRAME: RefCell<Option<Vec<Hit>>> = const { RefCell::new(None) };
}

pub(super) fn begin(enabled: bool) {
    FRAME.set(enabled.then(Vec::new));
}

pub(super) fn modal() {
    super::selection::modal();
    FRAME.with_borrow_mut(|map| {
        if let Some(hits) = map { hits.clear(); }
    });
}

pub(super) fn hit(rect: Rect, target: Target) {
    if !rect.is_empty() {
        FRAME.with_borrow_mut(|map| {
            if let Some(hits) = map { hits.push(Hit { rect, target }); }
        });
    }
}

pub(super) fn row(area: Rect, y: usize) -> Rect {
    if y >= usize::from(area.height) { return Rect::default(); }
    Rect { y: area.y + y as u16, height: 1, ..area }
}

pub(super) fn part(area: Rect, x: usize, len: usize) -> Rect {
    if x >= usize::from(area.width) { return Rect::default(); }
    let width = len.min(usize::from(area.width) - x) as u16;
    Rect { x: area.x + x as u16, width, ..area }
}

fn spec(name: &str) -> Option<KeyEvent> {
    let code = match name {
        "↑" => KeyCode::Up, "↓" => KeyCode::Down,
        "←" => KeyCode::Left, "→" => KeyCode::Right,
        "↵" => KeyCode::Enter,
        _ => return crate::config::parse_key_spec(name).map(|(code, mods)| KeyEvent::new(code, mods)),
    };
    Some(code.into())
}

/// Called only on program-owned hint lines, never on user or agent text.
pub(super) fn hints(area: Rect, line: &Line) {
    footer(area, line, None);
}

pub(super) fn footer(area: Rect, line: &Line, permission: Option<usize>) {
    let mut x = 0;
    for (i, span) in line.spans.iter().enumerate() {
        let start = x;
        x += span.width();
        if span.style != theme::key() { continue; }
        if x > area.width as usize || area.height == 0 { continue; }
        let name = span.content.trim();
        // Range captions describe multiple actions. Only visible digits name an action.
        if matches!(name.as_bytes(), [b'1', b'-', b'0'..=b'9']) || name == "1–4" {
            for (offset, c) in name.chars().enumerate().filter(|(_, c)| c.is_ascii_digit()) {
                hit(part(area, start + offset, 1), Target::Key(KeyCode::Char(c).into()));
            }
            continue;
        }
        if name == "/pause" {
            hit(part(area, start, span.width() + line.spans.get(i + 1).map_or(0, |s| s.width())), Target::Console(Pointer::Pause));
            continue;
        }
        if name == "^s" {
            hit(part(area, start, span.width()), Target::Key(spec("ctrl+s").unwrap()));
            continue;
        }
        let label = line.spans.get(i + 1).map_or(0, |s| s.width());
        let rect = part(area, start, span.width() + label);
        if name == "enter" && let Some(i) = permission {
            hit(rect, Target::Console(Pointer::Permission(i)));
            continue;
        }
        let keys: &[&str] = match name {
            "↑↓" | "↑/↓" => &["↑", "↓"],
            "←→" | "←/→" => &["←", "→"],
            "Pg↑↓" | "pgup/dn" | "pgup/pgdn" | "PgUp/PgDn" | "PgUp PgDn" => &["pgup", "pgdn"],
            "g G" => &["g", "G"], "[]" | "[/]" => &["[", "]"],
            "a m e o" => &["a", "m", "e", "o"], "a m e" => &["a", "m", "e"],
            "enter y" | "y enter" => &["enter"], "esc n" | "n esc" => &["esc"],
            "tab ↑↓" => &["tab"],
            _ => &[name],
        };
        for (i, key) in keys.iter().enumerate() {
            if let Some(event) = spec(key) {
                let w = usize::from(rect.width);
                let boundary = |j| if j == keys.len() { w } else { j * span.width() / keys.len() };
                hit(part(rect, boundary(i), boundary(i + 1) - boundary(i)), Target::Key(event));
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Mouse {
    pub(super) selection: super::selection::Selection,
    pub(super) clipboard: super::clipboard::Clipboard,
    size: Rect,
    hits: Vec<Hit>,
    pressed: Option<(Hit, Position)>,
    last: Option<(Instant, Position, Hit)>,
    scope: String,
    request: Option<super::crew_card::Card>,
}

impl Mouse {
    pub(super) fn reset(&mut self) {
        self.selection = Default::default();
        self.cancel_press();
    }

    pub(super) fn cancel_press(&mut self) {
        self.pressed = None;
        self.last = None;
        self.hits.clear();
    }

    pub(super) fn finish(&mut self, size: Rect, scope: String) {
        let hits = FRAME.take().unwrap_or_default();
        if size != self.size || scope != self.scope || self.pressed.as_ref().is_some_and(|(p, _)| !hits.contains(p)) {
            self.pressed = None;
        }
        // A text click may focus the panel. Keep its click count if the text map still matches.
        if size != self.size { self.selection.clear(); }
        self.selection.finish();
        self.scope = scope;
        self.size = size;
        self.hits = hits;
    }

    pub(super) fn gesture(&mut self, event: MouseEvent) -> Option<(Target, bool)> {
        use MouseEventKind::*;
        let pos = Position::new(event.column, event.row);
        let wheel = matches!(event.kind, ScrollUp | ScrollDown | ScrollLeft | ScrollRight);
        let current = self.hits.iter().rev().find(|h| h.rect.contains(pos) && matches!(h.target, Target::Wheel | Target::Scroll(_) | Target::Cycle(..) | Target::Step(..)) == wheel);
        match event.kind {
            Down(MouseButton::Left) => self.pressed = current.cloned().map(|hit| (hit, pos)),
            Up(MouseButton::Left) => {
                let (pressed, start) = self.pressed.take()?;
                if start != pos || current != Some(&pressed) { return None; }
                let previous = self.last.take().filter(|(time, at, _)| {
                    time.elapsed() < Duration::from_millis(450) && at.x.abs_diff(pos.x) <= 1 && at.y == pos.y
                });
                if let Some((_, _, last)) = previous {
                    if pressed == last && matches!(pressed.target, Target::Row(..) | Target::Pick(_) | Target::New(..)
                        | Target::Console(Pointer::Menu(..) | Pointer::Sub(_) | Pointer::Role(_) | Pointer::Approval(_))) {
                        return Some((pressed.target, true));
                    }
                    return None;
                }
                self.last = Some((Instant::now(), pos, pressed.clone()));
                return Some((pressed.target, false));
            }
            _ if wheel => {
                self.pressed = None;
                self.last = None;
                return Some((current?.target.clone(), false));
            }
            _ => self.pressed = None,
        }
        None
    }
}

impl App {
    pub(super) fn finish_mouse(&mut self, size: Rect) {
        let scope = match &self.dialog {
            Some(Dialog::Delete(d)) => format!("delete {} {}", d.sid, d.native),
            Some(Dialog::StopCrew { sid }) => format!("stop {sid}"),
            Some(Dialog::Settings(s)) => format!("settings {:?} {} {:?}", s.tab, s.sel, s.confirm),
            Some(d) => format!("{:?}", std::mem::discriminant(d)),
            None if self.search.is_some() => "search".into(),
            None => match &self.screen {
                Screen::List => format!("list {:?} {:?}", self.view, self.selected().map(|s| &s.id)),
                Screen::Detail(d) => format!("detail {}", d.session.id),
                Screen::Console(c) => c.pointer_scope(),
            },
        };
        let request = match &self.screen { Screen::Console(c) => c.request(), _ => None };
        if request != self.mouse.request.as_ref() {
            self.mouse.pressed = None;
            self.mouse.selection.clear();
            self.mouse.request = request.cloned();
        }
        self.mouse.finish(size, scope);
    }

    fn active_picker(&mut self) -> Option<&mut super::crew_picker::Picker> {
        match &mut self.dialog {
            Some(Dialog::Settings(d)) => d.picker.as_mut().map(|(_, p)| p),
            Some(Dialog::CrewNew(d)) => d.picker_mut(),
            None => if let Screen::Console(c) = &mut self.screen { c.picker_mut() } else { None },
            _ => None,
        }
    }

    pub(super) fn drag_mouse(&mut self, event: MouseEvent) -> bool {
        if !matches!(event.kind, MouseEventKind::Drag(_)) { return false; }
        self.mouse.pressed = None;
        self.mouse.last = None;
        if !self.ctx.cfg.frag.mouse || !event.modifiers.is_empty() { return self.mouse.selection.clear(); }
        self.mouse.selection.handle(event).changed
    }

    pub(super) fn scroll_selection(&mut self, now: Instant) {
        use super::selection::Region;
        let Some((region, up)) = self.mouse.selection.step(now) else { return };
        match &mut self.screen {
            Screen::Console(c) if self.dialog.is_none() => c.scroll_selection(region, up),
            Screen::Detail(d) if region == Region::Detail => {
                d.scroll = if up { d.scroll.saturating_sub(1) } else { d.scroll + 1 };
            }
            _ => {}
        }
    }

    pub(super) fn on_mouse(&mut self, event: MouseEvent) {
        if !self.ctx.cfg.frag.mouse { return; }
        if let Screen::Console(c) = &self.screen && self.mouse.request.as_ref() != c.request() {
            self.mouse.pressed = None;
            return;
        }
        if matches!(event.kind, MouseEventKind::Drag(_)) { self.drag_mouse(event); return; }
        if !event.modifiers.is_empty() {
            self.mouse.pressed = None;
            self.mouse.selection.clear();
            return;
        }
        let pos = Position::new(event.column, event.row);
        if matches!(event.kind, MouseEventKind::Down(_)) {
            self.mouse.clipboard.dismiss();
            if self.mouse.hits.iter().rev().any(|hit| hit.rect.contains(pos) && matches!(hit.target,
                Target::Key(_) | Target::Status | Target::Console(Pointer::Permission(_) | Pointer::Option(_) | Pointer::Approval(_)))) {
                self.mouse.selection.clear();
                self.mouse.gesture(event);
                return;
            }
        }
        let selection = self.mouse.selection.handle(event);
        if let Some(text) = selection.copy { self.mouse.clipboard.copy(text); }
        if selection.consumed {
            self.mouse.pressed = None;
            self.mouse.last = None;
            return;
        }
        let Some((target, double)) = self.mouse.gesture(event) else { return };
        let direction = match event.kind {
            MouseEventKind::ScrollUp => KeyCode::Up,
            MouseEventKind::ScrollLeft => KeyCode::Left,
            MouseEventKind::ScrollRight => KeyCode::Right,
            _ => KeyCode::Down,
        };
        match target {
            Target::Console(pointer) => {
                if let Screen::Console(c) = &mut self.screen && self.dialog.is_none() && self.mouse.request.as_ref() == c.request() {
                    let result = c.pointer(&self.ctx, pointer, double);
                    self.console_action(result);
                }
            }
            Target::Scroll(pane) => {
                if let Screen::Console(c) = &mut self.screen && self.dialog.is_none() {
                    let result = c.wheel(&self.ctx, pane, direction);
                    self.console_action(result);
                }
            }
            Target::Status => {}
            Target::Help => self.dialog = Some(Dialog::Help),
            Target::Key(key) => self.on_key(key),
            Target::Wheel => self.on_key(direction.into()),
            Target::Cycle(at, n) => {
                if direction == KeyCode::Up && at > 0 { self.on_key(KeyCode::Left.into()); }
                if direction == KeyCode::Down && at + 1 < n { self.on_key(KeyCode::Right.into()); }
            }
            Target::View(view) => {
                self.search = None;
                self.change_view(view);
            }
            Target::Settings(index) => {
                if let Some(Dialog::Settings(st)) = &mut self.dialog {
                    st.tab = crate::settings::Tab::ALL[index];
                    st.sel = 0;
                    st.reload(&self.ctx, &self.cwd);
                }
            }
            Target::New(field, action) => {
                if let Some(Dialog::CrewNew(form)) = &mut self.dialog
                    && let Some(key) = form.click(&self.ctx, field, action, double)
                { self.on_key(key.into()); }
            }
            Target::Step(up, down) => {
                if let Some(key) = if direction == KeyCode::Up { up } else { down } { self.on_key(key.into()); }
            }
            Target::Pick(selection) => {
                if let Some(picker) = self.active_picker() {
                    picker.select(selection);
                    if double { self.on_key(KeyCode::Enter.into()); }
                }
            }
            Target::Text(at) => {
                if let Some(picker) = self.active_picker() { picker.place(at); return; }
                if let Some(input) = match &mut self.dialog {
                    Some(Dialog::CrewNew(d)) => d.edit_input(),
                    Some(Dialog::Rename(d)) => Some(&mut d.title),
                    Some(Dialog::Delete(d)) => Some(&mut d.typed),
                    Some(Dialog::PullRemote(d)) => { d.field = 1; Some(&mut d.cwd) }
                    Some(Dialog::Publish(d)) => { d.field = 1; Some(&mut d.topics_input) }
                    Some(Dialog::Settings(d)) => d.editing.as_mut().map(|(_, input)| input),
                    None => if let Screen::Console(c) = &mut self.screen { c.card_input() }
                        else { self.search.as_mut().map(|s| &mut s.query) },
                    _ => None,
                } { input.place(at); }
            }
            Target::Row(i, _) => {
                self.mouse.selection.offset = None;
                match &mut self.dialog {
                    Some(Dialog::Settings(st)) => {
                        st.sel = i;
                        st.copy = None;
                        st.confirm = None;
                    }
                    Some(Dialog::Pick(p)) if p.stage == super::app::PickStage::Segment => p.seg_sel = i,
                    Some(Dialog::Pick(p)) => p.sel = i,
                    Some(Dialog::Divergence(d)) => d.sel = i,
                    Some(Dialog::ShareSession(s)) => match &mut s.kind {
                        super::app::ShareSessionMode::Share { field, .. } => *field = i,
                        super::app::ShareSessionMode::Recovery { sel, .. } => *sel = i,
                    }
                    Some(Dialog::PullRemote(p)) => p.field = i,
                    Some(Dialog::Publish(p)) => p.field = i,
                    None => if let Some(s) = &mut self.search { s.sel = i; } else { self.sel = i; },
                    _ => return,
                }
                if double && matches!(self.dialog, None | Some(Dialog::Settings(_) | Dialog::Pick(_))) {
                    self.on_key(KeyCode::Enter.into());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::text::Span;

    #[test]
    fn clipped_and_grouped_hints_do_not_invent_actions() {
        begin(true);
        hints(Rect::new(0, 0, 12, 1), &Line::from(vec![Span::styled("1-3", theme::key()), Span::raw(" Choose")]));
        let controls = FRAME.take().unwrap();
        assert_eq!(controls.len(), 2);
        assert!(controls.iter().all(|hit| hit.rect.right() <= 3 && !hit.rect.contains(Position::new(1, 0))));
        begin(true);
        hints(Rect::new(0, 0, 1, 1), &Line::styled("a m e o", theme::key()));
        assert!(FRAME.take().unwrap().len() <= 1);
    }
}
