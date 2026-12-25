//! Text positions belong to the renderer's logical rows, independent of the screen buffer.

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{Frame, layout::{Position, Rect}, text::Line};
use std::{cell::RefCell, ops::Range, sync::Arc, time::{Duration, Instant}};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Region { Detail, Preview, Dialog, HelpRight, Input, Crew, Message }

#[derive(PartialEq, Eq)]
struct Row {
    x: isize,
    bytes: Range<usize>,
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct Document {
    text: String,
    rows: Vec<Option<Row>>,
    soft: bool,
    started: bool,
}

impl Document {
    pub fn skip(&mut self) { self.rows.push(None); }

    pub fn push(&mut self, x: isize, text: &str, soft: bool) {
        if self.started && !self.soft { self.text.push('\n'); }
        self.started = true;
        self.soft = soft;
        let start = self.text.len();
        self.text.push_str(text);
        self.rows.push(Some(Row { x, bytes: start..self.text.len() }));
    }

    pub fn line(&mut self, line: &Line, x: isize, skip: usize) {
        let spans = &line.spans[skip.min(line.spans.len())..];
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        // wrap_line adds a zero-cell trailing span only when the logical line continues.
        let soft = spans.last().is_some_and(|s| s.content.is_empty()) && !text.is_empty();
        self.push(x, if soft { &text } else { text.trim_end_matches(' ') }, soft);
    }

    pub fn lines(lines: &[Line]) -> Self {
        let mut doc = Self::default();
        doc.extend(lines, 0);
        doc
    }

    pub fn extend(&mut self, lines: &[Line], border: isize) {
        for line in lines {
            let pad = line.spans.first().filter(|s| {
                let t = s.content.trim();
                (line.spans.len() > 1 && matches!(t, "" | "▌" | "│" | "•" | "▸" | "▾" | "$"))
                    || s.content.ends_with("│ ") && t == "│"
                    || t.strip_suffix('│').is_some_and(|n| n.trim().parse::<usize>().is_ok())
            });
            self.line(line, border + pad.map_or(0, |p| p.width() as isize), usize::from(pad.is_some()));
        }
    }

    fn logical(&self, at: usize, whole: bool) -> Range<usize> {
        let start = self.text[..at].rfind('\n').map_or(0, |n| n + 1);
        let end = self.text[at..].find('\n').map_or(self.text.len(), |n| at + n);
        if whole { return start..end; }
        self.text[start..end].split_word_bound_indices().map(|(i, s)| start + i..start + i + s.len())
            .find(|r| r.contains(&at)).unwrap_or(at..at)
    }
}

#[derive(Clone)]
struct Area {
    region: Region,
    rect: Rect,
    top: usize,
    doc: Arc<Document>,
}

impl Area {
    fn point(&self, pos: Position, clamp: bool) -> Option<Range<usize>> {
        let row = self.top + usize::from(pos.y.clamp(self.rect.y, self.rect.bottom() - 1) - self.rect.y);
        let Some(Some(line)) = self.doc.rows.get(row) else {
            if !clamp { return None; }
            let end = self.doc.rows[..row.min(self.doc.rows.len())].iter().rev().flatten()
                .next().map_or(0, |l| l.bytes.end);
            return Some(end..end);
        };
        let mut x = line.x;
        let col = pos.x.clamp(self.rect.x, self.rect.right() - 1) as isize - self.rect.x as isize;
        if col < x { return clamp.then_some(line.bytes.start..line.bytes.start); }
        for (i, g) in self.doc.text[line.bytes.clone()].grapheme_indices(true) {
            x += g.width() as isize;
            if col < x {
                let start = line.bytes.start + i;
                return Some(start..start + g.len());
            }
        }
        clamp.then_some(line.bytes.end..line.bytes.end)
    }
}

#[derive(Default)]
struct Map {
    areas: Vec<Area>,
    offset: Option<(Region, usize)>,
}

thread_local! {
    static FRAME: RefCell<Option<Map>> = const { RefCell::new(None) };
}

pub(super) fn begin(enabled: bool, offset: Option<(Region, usize)>) {
    FRAME.set(enabled.then(|| Map { areas: Vec::new(), offset }));
}

pub(super) fn modal() {
    FRAME.with_borrow_mut(|frame| {
        if let Some(map) = frame { map.areas.clear(); }
    });
}

pub(super) fn offset(region: Region, top: usize, max: usize) -> usize {
    FRAME.with_borrow(|frame| frame.as_ref().and_then(|m| m.offset)
        .filter(|(r, _)| *r == region).map_or(top, |(_, n)| n.min(max)))
}

pub(super) fn register(region: Region, rect: Rect, top: usize, doc: Arc<Document>) {
    if rect.is_empty() || doc.text.is_empty() { return; }
    FRAME.with_borrow_mut(|frame| {
        if let Some(map) = frame { map.areas.push(Area { region, rect, top, doc }); }
    });
}

struct Mark {
    area: Area,
    anchor: Range<usize>,
    range: Range<usize>,
    held: bool,
    dragging: bool,
    pos: Position,
}

impl Mark {
    fn extend(&mut self, pos: Position) -> bool {
        self.pos = pos;
        let Some(end) = self.area.point(pos, true) else { return false };
        let range = self.anchor.start.min(end.start)..self.anchor.end.max(end.end);
        let changed = !self.dragging || self.range != range;
        self.dragging = true;
        self.range = range;
        changed
    }
}

#[derive(Default)]
pub(super) struct Response {
    pub copy: Option<String>,
    pub consumed: bool,
    pub changed: bool,
}

#[derive(Default)]
pub(super) struct Selection {
    areas: Vec<Area>,
    mark: Option<Mark>,
    clicks: Option<(Instant, Region, Position, u8)>,
    pub offset: Option<(Region, usize)>,
    last_step: Option<Instant>,
}

impl Selection {
    #[cfg(test)]
    pub fn text(&self) -> Option<&str> {
        self.mark.as_ref().filter(|m| m.dragging).map(|m| &m.area.doc.text[m.range.clone()])
    }

    pub fn clear(&mut self) -> bool {
        self.clicks = None;
        self.offset = None;
        self.mark.take().is_some_and(|m| m.dragging)
    }

    /// The click opened something: a second quick one is of that, not for a word.
    pub fn opened(&mut self) { self.clicks = None; }

    pub fn finish(&mut self) {
        self.areas = FRAME.take().unwrap_or_default().areas;
        if let Some(mark) = &mut self.mark {
            let Some(area) = self.areas.iter().find(|a| a.region == mark.area.region && a.rect == mark.area.rect
                && a.doc == mark.area.doc) else { self.clear(); return };
            let moved = mark.area.top != area.top;
            mark.area = area.clone();
            if moved && mark.held && mark.dragging { mark.extend(mark.pos); }
        }
    }

    pub fn handle(&mut self, event: MouseEvent) -> Response {
        use MouseEventKind::*;
        let pos = Position::new(event.column, event.row);
        let mut out = Response::default();
        match event.kind {
            Down(MouseButton::Left) => {
                let clicks = self.clicks.take();
                out.changed = self.mark.take().is_some_and(|m| m.dragging);
                let Some((area, anchor)) = self.areas.iter().rev().filter(|a| a.rect.contains(pos))
                    .find_map(|a| a.point(pos, false).map(|p| (a.clone(), p))) else {
                    // Preserve the viewport until the matching release has been routed.
                    return out;
                };
                let n = clicks.filter(|(time, region, last, _)| *region == area.region && *last == pos
                    && time.elapsed() < Duration::from_millis(450)).map_or(1, |(_, _, _, n)| n + 1);
                self.clicks = Some((Instant::now(), area.region, pos, n));
                self.mark = Some(Mark { area, range: anchor.clone(), anchor, held: true, dragging: false, pos });
            }
            Drag(MouseButton::Left) => {
                out.consumed = true;
                self.clicks = None;
                if let Some(mark) = &mut self.mark && mark.held { out.changed = mark.extend(pos); }
            }
            Up(MouseButton::Left) => {
                let Some(mark) = self.mark.as_mut().filter(|m| m.held) else {
                    self.offset = None;
                    return out;
                };
                mark.held = false;
                if mark.dragging || mark.pos != pos {
                    self.clicks = None;
                    mark.extend(pos);
                } else if let Some((_, region, _, n @ 2..)) = self.clicks && region != Region::Preview {
                    mark.range = mark.area.doc.logical(mark.anchor.start, n >= 3);
                    mark.dragging = true;
                    if n >= 3 { self.clicks = None; }
                } else { return out; }
                out.consumed = true;
                out.changed = true;
                if !mark.range.is_empty() { out.copy = Some(mark.area.doc.text[mark.range.clone()].to_owned()); }
            }
            Down(_) => out.changed = self.clear(),
            _ => {}
        }
        out
    }

    pub fn step(&mut self, now: Instant) -> Option<(Region, bool)> {
        let mark = self.mark.as_ref().filter(|m| m.held && m.dragging)?;
        let area = &mark.area;
        let up = mark.pos.y <= area.rect.y;
        let max = area.doc.rows.len().saturating_sub(area.rect.height as usize);
        if (up && area.top == 0) || (!up && (mark.pos.y < area.rect.bottom() - 1 || area.top >= max))
            || self.last_step.is_some_and(|t| now.duration_since(t) < Duration::from_millis(45)) { return None; }
        self.last_step = Some(now);
        if matches!(area.region, Region::Dialog | Region::HelpRight | Region::Preview) {
            let region = if area.region == Region::HelpRight { Region::Dialog } else { area.region };
            self.offset = Some((region, if up { area.top - 1 } else { area.top + 1 }));
        }
        Some((area.region, up))
    }

    pub fn at_edge(&self) -> bool {
        self.mark.as_ref().is_some_and(|m| {
            let a = &m.area;
            m.held && m.dragging && ((m.pos.y <= a.rect.y && a.top > 0)
                || (m.pos.y >= a.rect.bottom() - 1 && a.top + (a.rect.height as usize) < a.doc.rows.len()))
        })
    }

    pub fn paint(&self, frame: &mut Frame) {
        let Some(mark) = self.mark.as_ref().filter(|m| m.dragging) else { return };
        let a = &mark.area;
        for (y, row) in a.doc.rows.iter().skip(a.top).take(a.rect.height as usize).enumerate() {
            let Some(row) = row else { continue };
            let start = row.bytes.start.max(mark.range.start);
            let end = row.bytes.end.min(mark.range.end);
            if start >= end { continue; }
            let left = row.x + a.doc.text[row.bytes.start..start].width() as isize;
            let right = left + a.doc.text[start..end].width() as isize;
            let rect = super::mouse::part(super::mouse::row(a.rect, y), left.max(0) as usize,
                (right.max(0) - left.max(0)) as usize);
            if !rect.is_empty() { frame.buffer_mut().set_style(rect, super::theme::hit()); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyModifiers, MouseEventKind::*};

    fn event(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE }
    }
    fn setup(lines: &[(&str, bool)]) -> Selection {
        let mut doc = Document::default();
        for &(text, soft) in lines { doc.push(0, text, soft); }
        begin(true, None);
        register(Region::Detail, Rect::new(1, 1, 12, 3), 0, doc.into());
        let mut s = Selection::default();
        s.finish();
        s
    }
    #[test]
    fn code_is_copied_without_its_gutter_and_a_split_command_as_one() {
        use crate::tui::code::{Lang, rows};
        let copied = |text: &str, lang, width| Document::lines(&rows(text, lang, "  $ ", width)).text;
        let command = "cargo test --quiet && cargo clippy --quiet | tail";
        for width in [20, 30, 60] { assert_eq!(copied(command, Lang::Shell, width), command, "{width}"); }
        let command = "git status --short; ls public | head -3;  cat server.js & wait";
        for width in [20, 30, 60] { assert_eq!(copied(command, Lang::Shell, width), command, "{width}"); }
        for width in [30, 60] { assert_eq!(copied("a = 1\n\nb = 2", Lang::Python, width), "a = 1\n\nb = 2", "{width}"); }
    }

    #[test]
    fn drag_across_wraps_clamps_to_one_pane_and_preserves_graphemes() {
        let mut s = setup(&[("a界👨‍👩‍👦 ", true), ("next", false), ("end", false)]);
        s.handle(event(Down(MouseButton::Left), 3, 1));
        s.handle(event(Drag(MouseButton::Left), 99, 99));
        assert_eq!(s.handle(event(Up(MouseButton::Left), 99, 99)).copy.as_deref(), Some("界👨‍👩‍👦 next\nend"));
        assert!(s.clear());
        assert!(!s.clear());
    }
    #[test]
    fn empty_numbered_rows_have_no_gutter_in_the_clipboard() {
        let doc = Document::lines(&[Line::raw("one"), Line::raw(" 2 │ "), Line::raw("three")]);
        assert_eq!(doc.text, "one\n\nthree");
    }

    #[test]
    fn word_and_line_clicks_use_logical_text() {
        let mut s = setup(&[("some wrap", true), ("ped text", false)]);
        for expected in [None, Some("wrapped"), Some("some wrapped text")] {
            s.handle(event(Down(MouseButton::Left), 2, 2));
            assert_eq!(s.handle(event(Up(MouseButton::Left), 2, 2)).copy.as_deref(), expected);
        }
    }
    #[test]
    fn changed_text_during_drag_cancels_copy() {
        let mut s = setup(&[("old", false)]);
        s.handle(event(Down(MouseButton::Left), 1, 1));
        s.handle(event(Drag(MouseButton::Left), 3, 1));
        let mut doc = Document::default();
        doc.push(0, "new", false);
        begin(true, None);
        register(Region::Detail, Rect::new(1, 1, 12, 3), 0, doc.into());
        s.finish();
        assert!(s.handle(event(Up(MouseButton::Left), 3, 1)).copy.is_none());
    }
}
