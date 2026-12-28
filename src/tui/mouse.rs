//! Each frame records controls in paint order. Only the top layer receives input.
use super::{app::{App, Dialog, Screen, View}, theme};
use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{buffer::Buffer, layout::{Position, Rect}, style::Modifier, text::Line};
use std::{cell::RefCell, time::{Duration, Instant}};

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Target {
    Key(KeyEvent),
    /// What a digit says to the card with this number. A card never changes, so both name one decision.
    Card(i64, char),
    /// An entry of the list of slash commands.
    Slash(String),
    /// The name of a file: a click shows it in the file manager.
    File(std::path::PathBuf),
    Help,
    Status,
    Row(usize, String),
    View(View),
    Settings(usize),
    Text(usize),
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
        "shift+↑" => return Some(KeyEvent::new(KeyCode::Up, crossterm::event::KeyModifiers::SHIFT)),
        "shift+↓" => return Some(KeyEvent::new(KeyCode::Down, crossterm::event::KeyModifiers::SHIFT)),
        _ => return crate::config::parse_key_spec(name).map(|(code, mods)| KeyEvent::new(code, mods)),
    };
    Some(code.into())
}

/// Called only on program-owned hint lines, never on user or agent text.
pub(super) fn hints(area: Rect, line: &Line) { targets(area, line, Target::Key); }

/// The keys of a card. A press on one is void once another card has its place.
pub(super) fn card_hints(area: Rect, line: &Line, card: i64) {
    targets(area, line, |key| match key.code {
        KeyCode::Char(digit) => Target::Card(card, digit),
        _ => Target::Key(key),
    });
}

fn targets(area: Rect, line: &Line, target: impl Fn(KeyEvent) -> Target) {
    let mut x = 0;
    for (i, span) in line.spans.iter().enumerate() {
        let start = x;
        x += span.width();
        if span.style != theme::key() && span.style != theme::pill() { continue; }
        if x > area.width as usize || area.height == 0 { continue; }
        let name = span.content.trim();
        // Range captions describe multiple actions. Only visible digits name an action.
        if matches!(name.as_bytes(), [b'1', b'-', b'0'..=b'9']) || name == "1–4" {
            for (offset, c) in name.chars().enumerate().filter(|(_, c)| c.is_ascii_digit()) {
                hit(part(area, start + offset, 1), target(KeyCode::Char(c).into()));
            }
            continue;
        }
        if name == "shift+↑↓" {
            hit(part(area, start, 7), target(spec("shift+↑").unwrap()));
            hit(part(area, start + 7, 1), target(spec("shift+↓").unwrap()));
            continue;
        }
        if name == "^s" {
            hit(part(area, start, span.width()), target(spec("ctrl+s").unwrap()));
            continue;
        }
        let label = line.spans.get(i + 1).map_or(0, |s| s.width());
        let rect = part(area, start, span.width() + label);
        let keys: &[&str] = match name {
            "↑↓" | "↑/↓" => &["↑", "↓"],
            "←→" | "←/→" => &["←", "→"],            "Pg↑↓" | "pgup/dn" | "pgup/pgdn" | "PgUp/PgDn" | "PgUp PgDn" => &["pgup", "pgdn"],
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
                hit(part(rect, boundary(i), boundary(i + 1) - boundary(i)), target(event));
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
    /// Where the mouse is, once it has moved.
    over: Option<Position>,
}

/// What a click here would do something with.
fn on(hits: &[Hit], at: Position) -> Option<&Hit> {
    hits.iter().rev().find(|hit| hit.rect.contains(at) && !matches!(hit.target, Target::Wheel | Target::Cycle(..)))
        .filter(|hit| !matches!(hit.target, Target::Text(_) | Target::Status))
}

/// Marks what the mouse is on, from its first letter to its last one, with all rows of the same entry. Called once all of the frame is drawn.
pub(super) fn hover(buffer: &mut Buffer, mouse: &Mouse) {
    let Some(at) = mouse.over else { return };
    FRAME.with_borrow(|map| {
        let Some(hits) = map else { return };
        let Some(hit) = on(hits, at) else { return };
        let rows = |other: &&Hit| *other == hit || matches!(hit.target, Target::Row(..)) && other.target == hit.target;
        for hit in hits.iter().filter(rows) {
            for row in hit.rect.intersection(buffer.area).rows() {
                let blank = |cell: &ratatui::buffer::Cell| cell.symbol().trim().is_empty();
                let filled = |cell: &ratatui::buffer::Cell| cell.modifier.contains(Modifier::REVERSED);
                // The line goes on below the spaces between the words, but not beside them, nor beside a button. A button changes with its spaces.
                let whole = |cell: &ratatui::buffer::Cell| filled(cell) && theme::colored();
                let Some(last) = row.columns().map(|at| at.x).rfind(|&x| !blank(&buffer[(x, row.y)]) || whole(&buffer[(x, row.y)])) else { continue };
                let mut begun = false;
                for x in row.x..=last {
                    let cell = &mut buffer[(x, row.y)];
                    if blank(cell) && !whole(cell) && (!begun || filled(cell)) { continue; }
                    begun = !filled(cell);
                    cell.set_style(if begun { theme::hover() } else { theme::hover_button() });
                }
            }
        }
    });
}

impl Mouse {
    pub(super) fn reset(&mut self) {
        self.selection = Default::default();
        self.cancel_press();
    }

    pub(super) fn cancel_press(&mut self) {
        self.over = None;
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

    /// The mouse is somewhere else. Says whether something else stands out now.
    fn moved(&mut self, to: Option<Position>) -> bool {
        let before = self.over.and_then(|at| on(&self.hits, at)).cloned();
        self.over = to;
        before.as_ref() != to.and_then(|at| on(&self.hits, at))
    }

    pub(super) fn gesture(&mut self, event: MouseEvent) -> Option<(Target, bool)> {
        use MouseEventKind::*;
        let pos = Position::new(event.column, event.row);
        let wheel = matches!(event.kind, ScrollUp | ScrollDown | ScrollLeft | ScrollRight);
        let current = self.hits.iter().rev().find(|h| h.rect.contains(pos) && matches!(h.target, Target::Wheel | Target::Cycle(..)) == wheel);
        match event.kind {
            Down(MouseButton::Left) => self.pressed = current.cloned().map(|hit| (hit, pos)),
            Up(MouseButton::Left) => {
                let (pressed, start) = self.pressed.take()?;
                if start != pos || current != Some(&pressed) { return None; }
                let previous = self.last.take().filter(|(time, at, _)| {
                    time.elapsed() < Duration::from_millis(450) && at.x.abs_diff(pos.x) <= 1 && at.y == pos.y
                });
                if let Some((_, _, last)) = previous {
                    if pressed == last && matches!(pressed.target, Target::Row(..)) {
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
            Some(Dialog::Settings(s)) => format!("settings {:?} {}", s.tab, s.sel),
            Some(d) => format!("{:?}", std::mem::discriminant(d)),
            None if self.search.is_some() => "search".into(),
            None => match &self.screen {
                Screen::List => format!("list {:?} {:?}", self.view, self.selected().map(|s| &s.id)),
                Screen::Detail(d) => format!("detail {}", d.session.id),
                Screen::Crew(window) => format!("crew {} {}", window.session, window.chosen_entry()),
            },
        };
        self.mouse.finish(size, scope);
    }

    pub(super) fn drag_mouse(&mut self, event: MouseEvent) -> bool {
        if event.kind == MouseEventKind::Moved { return self.mouse.moved(Some(Position::new(event.column, event.row))); }
        if !matches!(event.kind, MouseEventKind::Drag(_)) { return false; }
        self.mouse.over = None;
        self.mouse.pressed = None;
        self.mouse.last = None;
        if !self.ctx.cfg.frag.mouse || !event.modifiers.is_empty() { return self.mouse.selection.clear(); }
        self.mouse.selection.handle(event).changed
    }

    pub(super) fn scroll_selection(&mut self, now: Instant) {
        use super::selection::Region;
        let Some((region, up)) = self.mouse.selection.step(now) else { return };
        match &mut self.screen {
            Screen::Detail(d) if region == Region::Detail => {
                d.scroll = if up { d.scroll.saturating_sub(1) } else { d.scroll + 1 };
            }
            Screen::Crew(_) if region == Region::Crew => self.scroll_crew(!up, 1),
            _ => {}
        }
    }

    pub(super) fn on_mouse(&mut self, event: MouseEvent) {
        if !self.ctx.cfg.frag.mouse { return; }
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
                Target::Key(_) | Target::Card(..) | Target::Slash(_) | Target::Status)) {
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
        // Enter was pressed: only the keys that leave the dialog still count.
        if self.is_opening() && !matches!(target, Target::Key(_)) { return; }
        if matches!(target, Target::Row(..)) { self.mouse.selection.opened(); }
        let direction = match event.kind {
            MouseEventKind::ScrollUp => KeyCode::Up,
            MouseEventKind::ScrollLeft => KeyCode::Left,
            MouseEventKind::ScrollRight => KeyCode::Right,
            _ => KeyCode::Down,
        };
        // A click is no yes to bypass, whatever it is on. A key it stands for speaks for itself.
        if !matches!(target, Target::Status | Target::Wheel | Target::Key(_)) && let Screen::Crew(window) = &mut self.screen { window.no_bypass(); }
        match target {
            Target::Status => {}
            Target::Help => self.dialog = Some(Dialog::Help),
            Target::Key(key) => self.on_key(key),
            Target::Card(id, digit) => self.click_card(id, digit),
            Target::Slash(name) => self.click_slash(name),
            Target::File(path) => self.show_file(path),
            Target::Wheel if self.dialog.is_none() && matches!(self.screen, Screen::Crew(_)) => self.scroll_crew(direction == KeyCode::Down, 3),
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
                let tab = crate::settings::Tab::ALL[index];
                self.crews_on();
                let sel = self.first_row(tab);
                if let Some(Dialog::Settings(st)) = &mut self.dialog {
                    (st.tab, st.sel) = (tab, sel);
                    st.reload(&self.ctx);
                }
            }
            Target::Text(at) => {
                if let Some(input) = match &mut self.dialog {
                    Some(Dialog::Open(d)) => d.input(),
                    Some(Dialog::Rename(d)) => Some(&mut d.title),
                    Some(Dialog::Delete(d)) => Some(&mut d.typed),
                    Some(Dialog::Publish(d)) => { d.field = 1; Some(&mut d.topics_input) }
                    None if let Screen::Crew(window) = &mut self.screen => Some(&mut window.input),
                    None => self.search.as_mut().map(|s| &mut s.query),
                    _ => None,
                } { input.place(at); }
                if self.dialog.is_none() && matches!(self.screen, Screen::Crew(_)) { self.sync_line(); }
            }
            Target::Row(i, _) if self.dialog.is_none() && matches!(self.screen, Screen::Crew(_)) => self.click_crew(i, double),
            Target::Row(i, _) => {
                self.mouse.selection.offset = None;
                match &mut self.dialog {
                    Some(Dialog::Open(_)) => return self.click_open(i, double),
                    Some(Dialog::Settings(st)) => st.sel = i,
                    Some(Dialog::Pick(p)) if p.stage == super::app::PickStage::Segment => p.seg_sel = i,
                    Some(Dialog::Pick(p)) => p.sel = i,
                    Some(Dialog::ShareSession(s)) => match &mut s.kind {
                        super::app::ShareSessionMode::Share { field, .. } => *field = i,
                        super::app::ShareSessionMode::Recovery { sel, .. } => *sel = i,
                    }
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
