//! Terminal UI (SPEC §14). `app` holds state and key handling, `ui` draws, `theme` has the styles.

pub mod app;
mod background;
mod console;
mod crew_card;
mod crew_chat;
mod crew_diff;
mod crew_host;
mod crew_input;
pub mod path_search;
mod crew_new;
mod crew_picker;
mod crew_quota;
mod crew_notify;
mod crew_state;
mod markdown;
pub mod theme;
pub mod ui;

#[cfg(test)]
mod tests;

use crate::cli::Ctx;
use anyhow::Result;
use app::App;
use crossterm::cursor::{SetCursorStyle, Show};
use crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::{IsTerminal, Stdout, stdout};
use std::time::{Duration, Instant};

type Term = Terminal<CrosstermBackend<Stdout>>;

fn leave() {
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), DisableBracketedPaste, LeaveAlternateScreen, SetCursorStyle::DefaultUserShape, Show);
}

fn enter(term: Option<&mut Term>) -> Result<background::Startup> {
    enable_raw_mode()?;
    let startup = if term.is_none() { background::probe() } else { background::Startup::default() };
    execute!(stdout(), EnterAlternateScreen, EnableBracketedPaste, SetCursorStyle::SteadyBlock)?;
    if let Some(t) = term {
        t.clear()?;
    }
    Ok(startup)
}

fn draw(term: &mut Term, app: &mut App) -> Result<()> {
    term.draw(|f| ui::draw(f, app))?;
    Ok(())
}

pub fn run() -> Result<()> {
    if !std::io::stdin().is_terminal() || !stdout().is_terminal() {
        anyhow::bail!("the TUI needs an interactive terminal (try `frag ls`)");
    }
    let mut ctx = Ctx::open()?;
    // First start: the wizard chooses the agents and what to copy from them.
    if !ctx.cfg.frag.configured {
        crate::setup::interactive()?;
        ctx = Ctx::open()?;
    }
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
    let startup = enter(None)?;
    let res = (|| -> Result<()> {
        let mut term = Terminal::new(CrosstermBackend::new(stdout()))?;
        let mut app = App::new(ctx);
        app.live = crate::live::Live::start(&app.ctx.paths);
        refresh_with_status(&mut term, &mut app, "indexing native transcripts…")?;
        app.resume_rate_limited();
        let res = event_loop(&mut term, &mut app, startup);
        app.shutdown();
        res
    })();
    leave();
    res
}

fn refresh_with_status(term: &mut Term, app: &mut App, text: &str) -> Result<()> {
    app.busy = Some(text.to_string());
    draw(term, app)?;
    app.refresh();
    app.busy = None;
    Ok(())
}

fn event_loop(term: &mut Term, app: &mut App, startup: background::Startup) -> Result<()> {
    let background::Startup { mut keys, mut late } = startup;
    // Start the window after indexing, since replies may already be queued on stdin.
    let expires = Instant::now() + Duration::from_secs(2);
    while !app.quit {
        // Poll faster while the UI shows live activity.
        let animating = app.tick();
        draw(term, app)?;
        if app.want_refresh {
            app.want_refresh = false;
            if app.workspace == "personal" {
                refresh_with_status(term, app, "re-indexing…")?;
            } else {
                app.busy = Some("syncing workspace…".to_string());
                draw(term, app)?;
                app.refresh_with_workspace_sync();
                app.busy = None;
            }
            continue;
        }
        if let Some(p) = app.pending.take() {
            match p {
                app::Pending::Edit { .. } | app::Pending::CrewEdit { .. } => {
                    // Suspend: normal screen, cooked mode, visible cursor.
                    leave();
                    app.execute(p);
                    enter(Some(term))?;
                }
            }
            continue;
        }
        if late.is_some() && Instant::now() >= expires && let Some(filter) = late.take() {
            filter.expire(&mut keys);
        }
        let mut wait = Duration::from_millis(if animating { 33 } else { 500 });
        if late.is_some() {
            wait = wait.min(expires.saturating_duration_since(Instant::now()));
        }
        if keys.is_empty() && event::poll(wait)? {
            // Drain a queued reply without redrawing the screen for each hex digit.
            loop {
                match event::read()? {
                    Event::Key(key) => {
                        if let Some(filter) = &mut late {
                            if filter.feed(key, &mut keys) { late = None; }
                        } else {
                            keys.push(key);
                        }
                    }
                    Event::Paste(text) => app.on_paste(&text),
                    _ => {}
                }
                if late.is_none() || !keys.is_empty() || !event::poll(Duration::ZERO)? { break; }
            }
        }
        for key in keys.drain(..) {
            app.on_key(key);
            if app.quit { break; }
        }
    }
    Ok(())
}
