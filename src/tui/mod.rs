//! Terminal UI (SPEC §14). `app` holds state and key handling, `ui` draws, `theme` has the styles.

pub mod app;
mod console;
mod crew_card;
mod crew_chat;
mod crew_diff;
mod crew_host;
mod crew_input;
mod crew_new;
mod crew_notify;
mod crew_state;
pub mod theme;
pub mod ui;

#[cfg(test)]
mod tests;

use crate::bg;
use crate::cli::Ctx;
use anyhow::Result;
use app::App;
use crossterm::cursor::Show;
use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::{IsTerminal, Stdout, stdout};
use std::sync::Arc;
use std::time::Duration;

type Term = Terminal<CrosstermBackend<Stdout>>;

fn leave() {
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), LeaveAlternateScreen, Show);
}

fn enter(term: Option<&mut Term>) -> Result<()> {
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen)?;
    if let Some(t) = term {
        t.clear()?;
    }
    Ok(())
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
    let agy = crate::model::AgentKind::Agy;
    let mut model_refresh = (std::env::var_os("FRAG_CREW_MOCK_SCRIPT").is_none() && ctx.cfg.agent_enabled(agy)).then(|| {
        let root = ctx.paths.agy_root();
        let cfg = ctx.cfg.agent(agy).clone();
        std::thread::spawn(move || crate::adapters::agy::catalog::refresh(&root, &cfg, false).unwrap_or(false))
    });
    let saved_termios = crate::pty::save_termios();
    enter(None)?;
    let res = (|| -> Result<()> {
        let mut term = Terminal::new(CrosstermBackend::new(stdout()))?;
        let mut app = App::new(ctx);
        refresh_with_status(&mut term, &mut app, "indexing native transcripts…")?;
        app.resume_rate_limited();
        let res = event_loop(&mut term, &mut app, &mut model_refresh, saved_termios);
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

fn event_loop(
    term: &mut Term,
    app: &mut App,
    model_refresh: &mut Option<std::thread::JoinHandle<bool>>,
    saved_termios: Option<crate::pty::SavedTermios>,
) -> Result<()> {
    while !app.quit {
        if model_refresh.as_ref().is_some_and(|job| job.is_finished())
            && model_refresh.take().unwrap().join().unwrap_or(false)
        {
            app.refresh_agy_models();
        }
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
        if let Some(link) = app.take_attach() {
            attach(term, app, link)?;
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
                app::Pending::Attach { sid } => match app.bg_link(&sid) {
                    Some(link) => app.begin_attach(link),
                    None => app.reload(),
                },
                // Stay inside the alternate screen: the agent runs in a PTY on its own thread,
                // so the main shell screen is never flashed or polluted. The TUI keeps drawing
                // ("starting …") until it runs.
                p => match app.start_hosted(p, saved_termios) {
                    Ok(link) => app.begin_attach(link),
                    Err(e) => app.apply_launch_outcome(Err(e)),
                },
            }
            continue;
        }
        if event::poll(Duration::from_millis(if animating { 33 } else { 500 }))? {
            match event::read()? {
                Event::Key(k) => app.on_key(k),
                Event::Resize(cols, rows) => bg::resize_all(&app.bg_links(), rows, cols),
                _ => {}
            }
        }
    }
    Ok(())
}

/// Puts a hosted agent on the terminal until it is detached or exits, then gives the terminal
/// back to the TUI.
fn attach(term: &mut Term, app: &mut App, link: Arc<bg::Link>) -> Result<()> {
    let key = app.ctx.cfg.keys.detach_key();
    let end = bg::attach(&link, key, &app.bg_links());
    let _ = enable_raw_mode();
    term.clear()?;
    match end {
        Ok(bg::AttachEnd::Detached) => app.detached(&link),
        // The launch thread syncs the session; `tick` takes its outcome in.
        Ok(bg::AttachEnd::Exited) => app.attach_exited(link),
        // The agent keeps running; the TUI is back.
        Err(e) => {
            app.detached(&link);
            app.apply_launch_outcome(Err(e.context("agent terminal")));
        }
    }
    Ok(())
}
