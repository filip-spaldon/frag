//! Terminal UI (SPEC §14). `app` holds state and key handling, `ui` draws, `theme` has the styles.

pub mod app;
mod clipboard;
mod crew_card;
mod crew_changes;
mod crew_chosen;
mod crew_context;
mod crew_later;
mod crew_list;
mod crew_detail;
mod crew_input;
mod code;
mod crew_motion;
mod crew_names;
mod crew_next;
mod crew_post;
mod crew_progress;
mod crew_roles;
mod crew_talk;
mod crew_window;
mod crew_work;
mod folder_names;
mod input;
mod markdown;
mod mouse;
mod open_dialog;
mod paste;
mod pictures;
mod role_form;
mod selection;
pub mod theme;
pub mod ui;

#[cfg(test)]
mod tests;

use crate::cli::Ctx;
use crate::host::colors;
use anyhow::Result;
use app::App;
use crossterm::cursor::{SetCursorStyle, Show};
use crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::{IsTerminal, Stdout, Write, stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

type Term = Terminal<CrosstermBackend<Stdout>>;

// SGR coordinates and all motion: what the mouse is on stands out. A terminal without 1003 keeps 1002.
fn capture(enabled: bool) -> Result<()> {
    let mut out = stdout().lock();
    out.write_all(if enabled { b"\x1b[?1006h\x1b[?1000h\x1b[?1002h\x1b[?1003h" } else { b"\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1006l" })?;
    out.flush()?;
    Ok(())
}

static SUSPEND: AtomicBool = AtomicBool::new(false);

extern "C" fn suspend_request(_: libc::c_int) {
    SUSPEND.store(true, Ordering::Relaxed);
}

fn leave() {
    let _ = capture(false);
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), DisableBracketedPaste, LeaveAlternateScreen, SetCursorStyle::DefaultUserShape, Show);
}

fn enter(term: Option<&mut Term>) -> Result<()> {
    enable_raw_mode()?;
    // modifyOtherKeys left on by an earlier program would hide shift+tab and capitals: crossterm drops those keys.
    execute!(stdout(), EnterAlternateScreen, crossterm::style::Print("\x1b[>4m"), EnableBracketedPaste, SetCursorStyle::SteadyBlock)?;
    if let Some(t) = term {
        t.clear()?;
    }
    pictures::forget();
    Ok(())
}

fn draw(term: &mut Term, app: &mut App) -> Result<()> {
    pictures::begin();
    // A terminal needs an image before the text that names it.
    let mut sent = Ok(());
    term.draw(|f| {
        ui::draw(f, app);
        sent = pictures::send(&mut stdout().lock());
    })?;
    sent?;
    Ok(())
}

pub fn run(crew: Option<String>) -> Result<()> {
    if !std::io::stdin().is_terminal() || !stdout().is_terminal() {
        anyhow::bail!("the TUI needs an interactive terminal (try `frag ls`)");
    }
    let ctx = Ctx::open()?;
    crate::private_start::end_orphans(&ctx.store, &ctx.paths)?;
    // Restore the terminal on panic, then let the previous hook print the message. Only for
    // the TUI's own thread: a worker's panic shows in its dialog, and restoring the terminal or
    // printing would break the screen the TUI keeps using.
    let main = std::thread::current().id();
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() != main {
            return;
        }
        leave();
        prev(info);
    }));
    let previous = unsafe { libc::signal(libc::SIGTSTP, suspend_request as *const () as libc::sighandler_t) };
    let res = (|| -> Result<()> {
        enter(None)?;
        // Before crossterm reads anything: the answers come in on the keyboard.
        let startup = colors::probe();
        let mut term = Terminal::new(CrosstermBackend::new(stdout()))?;
        let mut app = App::new(ctx);
        app.live = crate::live::Live::start(&app.ctx.paths);
        app.start_sync();
        app.hosts = crate::host::dir_of(&app.ctx.paths.data_dir).ok();
        if let Some(dir) = &app.hosts { crate::host::sweep(dir); }
        app.herdr = crate::herdr::Herdr::current();
        app.herdr_app = crate::herdr_app::HerdrApp::current();
        app.list_tabs();
        refresh_with_status(&mut term, &mut app, "indexing native transcripts…")?;
        match crew {
            Some(session) => app.show_crew(&session, true),
            None => app.offer_setup(),
        }
        let res = event_loop(&mut term, &mut app, startup, previous);
        app.shutdown();
        if app.herdr_app.is_some() { let _ = execute!(stdout(), crossterm::style::Print(crate::herdr_app::report(None))); }
        res
    })();
    leave();
    if previous != libc::SIG_ERR { unsafe { libc::signal(libc::SIGTSTP, previous); } }
    res
}

fn refresh_with_status(term: &mut Term, app: &mut App, text: &str) -> Result<()> {
    app.busy = Some(text.to_string());
    draw(term, app)?;
    app.refresh();
    app.busy = None;
    Ok(())
}

fn should_suspend(app: &App, key: event::KeyEvent) -> bool {
    key.code == event::KeyCode::Char('z') && key.modifiers == event::KeyModifiers::CONTROL
        && !matches!(&app.dialog, Some(app::Dialog::Settings(st)) if st.capturing_key.is_some())
        && !crate::config::KeyAction::ALL.iter().any(|&a| app.ctx.cfg.keys.matches(a, key))
}

/// Where events come from.
trait Source {
    fn poll(&mut self, time: Duration) -> std::io::Result<bool>;
    fn read(&mut self) -> std::io::Result<Event>;
}

struct Tty;

impl Source for Tty {
    fn poll(&mut self, time: Duration) -> std::io::Result<bool> { event::poll(time) }
    fn read(&mut self) -> std::io::Result<Event> { event::read() }
}

/// Reads what the terminal sends, and knows how long it can have waited for that.
struct Events<S> {
    source: S,
    held: Option<Event>,
    /// The last moment nothing waited. What was read since came after it.
    quiet: Instant,
}

impl<S: Source> Events<S> {
    fn new(source: S) -> Self { Events { source, held: None, quiet: Instant::now() } }

    fn wait(&mut self, time: Duration) -> Result<bool> {
        if self.held.is_some() || self.source.poll(Duration::ZERO)? { return Ok(true); }
        let came = self.source.poll(time)?;
        // Also when nothing came: until now nothing waited.
        self.quiet = Instant::now();
        Ok(came)
    }

    fn next(&mut self) -> Result<Event> { Ok(match self.held.take() { Some(event) => event, None => self.source.read()? }) }

    /// Adds the first key and those that come with it, where they can be a text (`text`) or an answer (`asks`).
    /// Returns the moment since which the first can have waited: to look for more moves `quiet` on.
    fn gather(&mut self, first: event::KeyEvent, keys: &mut Vec<event::KeyEvent>, began: Instant, text: bool, asks: bool) -> Result<Instant> {
        let since = self.quiet;
        keys.push(first);
        while (text || asks) && let Some(gap) = paste::Bursts::gap(keys, began, asks) && self.wait(gap)? {
            match self.next()? {
                Event::Key(key) => keys.push(key),
                other => { self.held = Some(other); break; }
            }
        }
        Ok(since)
    }
}

/// Does what keys that came together say. `began`: when the first was read. `since`: they are no older.
fn type_keys(app: &mut App, keys: Vec<event::KeyEvent>, bursts: &mut paste::Bursts, began: Instant, since: Instant) {
    app.press = app::Press { alone: bursts.alone(&keys, began), since: Some(since) };
    for typed in if app.takes_text() { bursts.split(keys, began) } else { keys.into_iter().map(paste::Typed::Key).collect() } {
        app.mouse.cancel_press();
        let key = match typed {
            paste::Typed::Key(key) => key,
            paste::Typed::Text(text) => { app.on_paste(&text); continue; }
        };
        if should_suspend(app, key) {
            SUSPEND.store(true, Ordering::Relaxed);
            continue;
        }
        app.on_key(key);
        if app.quit { break; }
    }
}

fn event_loop(term: &mut Term, app: &mut App, startup: colors::Startup, previous: libc::sighandler_t) -> Result<()> {
    let colors::Startup { mut keys, mut late } = startup;
    // Start the window after indexing, since replies may already be queued on stdin.
    let start = Instant::now();
    let expires = start + Duration::from_secs(2);
    let mut captured = false;
    let (mut bursts, mut began) = (paste::Bursts::default(), start);
    let (mut events, mut since) = (Events::new(Tty), start);
    while !app.quit {
        if SUSPEND.swap(false, Ordering::Relaxed) {
            app.mouse.reset();
            app.terminal_was_away();
            leave();
            captured = false;
            // Stop the foreground job together, including any shell wrapper waiting on us.
            // For a standalone terminal the kernel ignores SIGTSTP in the orphaned group.
            unsafe {
                let handler = libc::signal(libc::SIGTSTP, libc::SIG_DFL);
                if handler != libc::SIG_ERR {
                    let group = libc::getpgrp();
                    if group != libc::getsid(0) && group == libc::tcgetpgrp(libc::STDIN_FILENO) {
                        libc::kill(0, libc::SIGTSTP);
                    } else {
                        libc::raise(libc::SIGTSTP);
                    }
                    libc::signal(libc::SIGTSTP, handler);
                }
            }
            enter(Some(term))?;
        }
        if captured != app.ctx.cfg.frag.mouse {
            captured = app.ctx.cfg.frag.mouse;
            capture(captured)?;
        }
        // Poll faster while the UI shows live activity.
        app.mouse.clipboard.poll();
        app.scroll_selection(Instant::now());
        let animating = app.tick() || app.mouse.clipboard.busy() || app.mouse.selection.at_edge();
        draw(term, app)?;
        if let Some(words) = app.tell_terminal() { execute!(stdout(), crossterm::style::Print(words))?; }
        if let Some(p) = app.pending.take() {
            if matches!(p, app::Pending::Open(_)) {
                app.execute(p);
                continue;
            }
            if let app::Pending::NewCrew(new) = &p {
                app.busy = Some(if new.solo.is_some() { "starting the session…" } else { "making the crew…" }.to_string());
                draw(term, app)?;
                app.execute(p);
                app.busy = None;
                continue;
            }
            // Suspend: normal screen, cooked mode, visible cursor.
            app.mouse.reset();
            leave();
            captured = false;
            if previous != libc::SIG_ERR { unsafe { libc::signal(libc::SIGTSTP, previous); } }
            app.execute(p);
            app.terminal_was_away();
            unsafe { libc::signal(libc::SIGTSTP, suspend_request as *const () as libc::sighandler_t); }
            enter(Some(term))?;
            continue;
        }
        if late.is_some() && Instant::now() >= expires && let Some(filter) = late.take() {
            filter.expire(&mut keys);
            since = start;
        }
        let moves = app.moves();
        let mut wait = Duration::from_millis(if animating { 33 } else if moves { crew_motion::STEP } else { 500 });
        if late.is_some() {
            wait = wait.min(expires.saturating_duration_since(Instant::now()));
        }
        let tick = Instant::now() + wait;
        if keys.is_empty() && events.wait(wait)? {
            // Process a burst of drag reports before drawing, without delaying a release.
            let until = Instant::now() + Duration::from_millis(8);
            let mut moved = false;
            loop {
                match events.next()? {
                    Event::Key(key) => {
                        began = Instant::now();
                        if let Some(filter) = &mut late {
                            if filter.feed(key, &mut keys) {
                                late = None;
                            }
                            // Others were held back until now.
                            since = if keys[..] == [key] { events.quiet } else { start };
                        } else {
                            since = events.gather(key, &mut keys, began, app.takes_text(), app.asks())?;
                        }
                        // The parts of a late reply come in one burst.
                        if late.is_none() || !keys.is_empty() || !events.wait(Duration::ZERO)? { break; }
                    }
                    Event::Mouse(mouse) if captured && matches!(mouse.kind,
                        event::MouseEventKind::Moved | event::MouseEventKind::Drag(_)) => {
                        moved |= app.drag_mouse(mouse);
                        let deadline = if moved { until } else { tick };
                        let left = deadline.saturating_duration_since(Instant::now());
                        if !left.is_zero() && events.wait(left)? { continue; }
                        break;
                    }
                    Event::Mouse(mouse) if captured => {
                        app.press = app::Press { alone: true, since: Some(events.quiet) };
                        app.on_mouse(mouse);
                        break;
                    }
                    Event::Paste(text) => { app.mouse.reset(); app.on_paste(&text); break; }
                    Event::Resize(..) | Event::FocusLost => { app.mouse.reset(); break; }
                    _ => break,
                }
            }
        }
        if !keys.is_empty() { type_keys(app, std::mem::take(&mut keys), &mut bursts, began, since); }
    }
    Ok(())
}

#[cfg(test)]
mod events_tests {
    use super::*;

    /// Keys, and when the terminal sends them.
    struct Script(std::collections::VecDeque<(Instant, char)>);

    impl Source for Script {
        fn poll(&mut self, time: Duration) -> std::io::Result<bool> {
            let until = Instant::now() + time;
            let next = self.0.front().map(|(at, _)| *at);
            std::thread::sleep(next.map_or(until, |at| at.min(until)).saturating_duration_since(Instant::now()));
            Ok(next.is_some_and(|at| at <= Instant::now()))
        }
        fn read(&mut self) -> std::io::Result<Event> { Ok(Event::Key(event::KeyCode::Char(self.0.pop_front().unwrap().1).into())) }
    }

    fn one(after: u64) -> (Events<Script>, Instant) {
        let start = Instant::now();
        (Events::new(Script([(start + Duration::from_millis(after), '1')].into())), start)
    }

    #[test]
    fn a_key_that_waited_does_not_get_younger_by_the_look_for_more() {
        let (mut events, start) = one(200);
        assert!(!events.wait(Duration::ZERO).unwrap());
        // The window works, and the key waits.
        std::thread::sleep(Duration::from_millis(300));
        assert!(events.wait(Duration::from_secs(1)).unwrap());
        let Event::Key(key) = events.next().unwrap() else { panic!("no key") };
        let mut keys = Vec::new();
        let since = events.gather(key, &mut keys, Instant::now(), true, true).unwrap();
        assert!(keys.len() == 1 && since < start + Duration::from_millis(200), "{:?}", since - start);
        assert!(events.quiet >= start + Duration::from_millis(300), "it did look for more");
    }

    #[test]
    fn a_wait_in_which_nothing_came_makes_the_next_key_younger() {
        let (mut events, start) = one(400);
        assert!(!events.wait(Duration::from_millis(100)).unwrap());
        std::thread::sleep(Duration::from_millis(350));
        assert!(events.wait(Duration::from_secs(1)).unwrap());
        assert!(events.quiet >= start + Duration::from_millis(100), "{:?}", events.quiet - start);
    }
}
