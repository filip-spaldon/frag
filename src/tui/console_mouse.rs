//! Pointer focus and scrolling for the console. Commands go through the keyboard handlers.
use super::*;
use crate::tui::mouse::{self, Target};
use crossterm::event::KeyCode;

#[derive(Clone, PartialEq, Eq)]
pub(in crate::tui) enum Pointer {
    Tab(char),
    Panel,
    Message(usize),
    Role(usize),
    Sub(usize),
    Diff(usize, String),
    Plan(i64, usize),
    Chat(crate::tui::crew_chat::ChatKey),
    Permission(usize),
    Option(usize),
    Approval(usize),
    Menu(usize, String),
    Pause,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) enum Pane { Body, Patch, Roles, RoleDetails, Card, Branch }

impl Console {
    pub(in crate::tui) fn pointer_scope(&self) -> String {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let selection = if self.tab == Tab::Diff {
            let mut hash = DefaultHasher::new();
            self.data.row.tracker.hash(&mut hash);
            format!("{} {}", self.diff.identity(), hash.finish())
        } else { String::new() };
        format!("{} {} {} {} {} {} {} {} {} {selection}", self.sid, self.tab as u8, self.panel,
            self.read_only(), self.choosing(), self.role_edit.is_some(), self.message_menu_open(),
            self.data.can_finish(), self.permission_choice)
    }

    pub(in crate::tui) fn request(&self) -> Option<&Card> { self.data.card.as_ref() }

    pub(in crate::tui) fn picker_mut(&mut self) -> Option<&mut Picker> {
        self.choose.as_mut().map(|(_, p, _)| p)
    }

    pub(in crate::tui) fn card_input(&mut self) -> Option<&mut Input> {
        if let Some((_, text)) = &mut self.role_edit { Some(text) } else { self.diff.input_mut() }
    }

    pub(in crate::tui) fn scroll_selection(&mut self, region: crate::tui::selection::Region, up: bool) {
        use crate::tui::selection::Region;
        let key = if up { KeyCode::Up } else { KeyCode::Down };
        match region {
            Region::Chat => self.chat.scroll_line(up),
            Region::Plan => self.plan_view.key(key),
            Region::Role => self.roles_view.scroll(if up { KeyCode::PageUp } else { KeyCode::PageDown }),
            Region::Patch => self.diff.scroll_line(up),
            Region::Card => self.scroll_card(key),
            _ => {}
        }
    }

    pub(in crate::tui) fn wheel(&mut self, ctx: &Ctx, pane: Pane, direction: KeyCode) -> Result<Option<Action>> {
        let up = direction == KeyCode::Up;
        let page = if up { KeyCode::PageUp } else { KeyCode::PageDown };
        let vertical = matches!(direction, KeyCode::Up | KeyCode::Down);
        self.armed = None;
        if self.subs.is_some() && pane != Pane::Body { return Ok(None); }
        match pane {
            Pane::Card if self.message_menu_open() || self.choosing() => {
                    if vertical { return self.key(ctx, direction.into()); }
                }
            Pane::Card if vertical && self.data.card.as_ref().is_some_and(Card::is_approvals) => {
                self.choose_approval(if up { self.approval_index.saturating_sub(1) } else { self.approval_index + 1 });
            }
            Pane::Card if vertical => self.scroll_card(direction),
            Pane::Roles if vertical => return self.role_key(ctx, direction.into()),
            Pane::RoleDetails if vertical => self.roles_view.scroll(page),
            Pane::Body if self.tab == Tab::Chat && vertical => self.chat.wheel(up),
            Pane::Body if self.tab == Tab::Plan && vertical => self.plan_view.key(direction),
            Pane::Body if self.tab == Tab::Roles && vertical => {
                if self.subs.is_some() { return self.subagent_key(ctx, direction.into()); }
                return self.role_key(ctx, direction.into());
            }
            Pane::Body | Pane::Patch | Pane::Branch if self.tab == Tab::Diff && !self.diff.confirming() => {
                let key = match pane {
                    Pane::Patch if vertical => page,
                    Pane::Branch => KeyCode::Char(if up { '[' } else { ']' }),
                    _ => direction,
                };
                self.diff.key(&self.data.tracker, key.into(), false, self.data.can_finish())?;
            }
            _ => {}
        }
        Ok(None)
    }

    pub(in crate::tui) fn pointer(&mut self, ctx: &Ctx, pointer: Pointer, double: bool) -> Result<Option<Action>> {
        if self.choosing() || self.role_edit.is_some() || self.diff.confirming() { return Ok(None); }
        if self.message_menu_open() && !matches!(pointer, Pointer::Menu(..) | Pointer::Message(_)) { return Ok(None); }
        if self.subs.is_some() && !matches!(pointer, Pointer::Sub(_)) { return Ok(None); }
        if !matches!(pointer, Pointer::Option(_)) { self.armed = None; }
        match pointer {
            Pointer::Tab(number) => {
                self.panel = true;
                return self.key(ctx, KeyCode::Char(number).into());
            }
            Pointer::Panel => self.panel = true,
            Pointer::Message(at) if !self.read_only() => {
                self.panel = false;
                let input = self.question_command.as_mut()
                    .or_else(|| self.answer.as_mut().map(|(_, a)| a)).unwrap_or(&mut self.input);
                input.place(at);
                if self.answer.is_none() || self.question_command.is_some() { self.update_message_menu(); }
            }
            Pointer::Pause if !self.read_only() => {
                self.panel = true;
                return Ok(self.pause());
            }
            Pointer::Role(i) => {
                self.panel = true;
                self.role_index = i;
                self.roles_view.reset_scroll();
                if double && self.tab != Tab::Roles { return self.key(ctx, KeyCode::Char('4').into()); }
            }
            Pointer::Sub(i) => {
                self.subs = Some(i);
                if double { return self.key(ctx, KeyCode::Enter.into()); }
            }
            Pointer::Diff(i, _) => {
                self.panel = true;
                self.diff.choose_row(i, &self.data.tracker);
            }
            Pointer::Plan(id, row) => {
                self.panel = true;
                self.plan_view.click(id, row);
            }
            Pointer::Chat(key) => {
                self.panel = true;
                self.chat.activate(ctx, &self.sid, key)?;
            }
            Pointer::Permission(i) if !self.read_only() => {
                let view = self.card_view.get();
                if let Some(card) = &self.data.card && view.id == card.id && card.is_permission()
                    && (view.buttons.get(i).is_some_and(Option::is_some) || view.permission_choice == Some(i))
                {
                    return Ok(self.permission_reply(card, i));
                }
            }
            Pointer::Option(i) | Pointer::Approval(i) if !self.read_only() && self.active_input().is_empty() && self.question_command.is_none() => {
                self.panel = false;
                let select = KeyCode::Char(char::from_digit(((i + 1) % 10) as u32, 10).unwrap());
                if double && self.data.card.as_ref().is_some_and(Card::is_approvals) {
                    return self.key(ctx, KeyCode::Enter.into());
                }
                return self.key(ctx, select.into());
            }
            Pointer::Menu(i, _) => {
                self.select_message(i);
                if double { return self.key(ctx, KeyCode::Enter.into()); }
            }
            _ => {}
        }
        Ok(None)
    }

    pub(super) fn card_controls(&self, area: Rect, lines: &[Line], cursor: Cursor) {
        if let Some((role, picker, _)) = &self.choose {
            mouse::modal();
            self.with_picker(*role, picker.agent(), |data| picker.controls(area, &data, lines, cursor.map(|c| c.0)));
        } else if self.message_menu_open() {
            mouse::modal();
            mouse::hit(area, Target::Scroll(Pane::Card));
            self.message_controls(area);
        } else if let Some((column, row)) = cursor {
            mouse::modal();
            if let Some((_, text)) = &self.role_edit { text.mouse_line(mouse::row(area, row), column); }
            else { self.diff.input_controls(mouse::row(area, row), column); }
        } else if self.tab == Tab::Diff && self.data.can_finish() {
            use crate::tui::selection::{self, Region, Document};
            mouse::hit(area, Target::Scroll(Pane::Branch));
            selection::register(Region::Card, area, 0, Document::lines(lines).into());
        } else if let Some(card) = self.data.card.as_ref() {
            mouse::hit(area, Target::Scroll(Pane::Card));
            let view = self.card_view.get();
            if view.id != card.id { return; }
            let height = area.height.min(view.visible_end.saturating_sub(view.offset) as u16);
            crate::tui::selection::register(crate::tui::selection::Region::Card, Rect { height, ..area },
                view.offset, self.card_text.borrow().clone());
            for (i, button) in view.buttons.iter().enumerate() {
                if let Some((x, y, w)) = *button {
                    let rect = mouse::part(mouse::row(area, y), x, w);
                    if rect.width as usize == w {
                        let action = if card.is_permission() { Pointer::Permission(i) }
                            else if card.is_approvals() { Pointer::Approval(i) } else { Pointer::Option(i) };
                        mouse::hit(rect, Target::Console(action));
                    }
                }
            }
        }
    }
}
