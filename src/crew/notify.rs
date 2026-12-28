//! Desktop notifications of a crew that works while nobody looks.

use super::db::{self, Kind, State};
use crate::store::Store;
use anyhow::Result;
use std::ffi::OsString;
use std::process::{Command, Stdio};

/// Tells the user that a crew needs them, has answered or was paused by frag, once per change.
pub struct Notifier {
    program: OsString,
    seen: Option<State>,
}

impl Default for Notifier {
    fn default() -> Self { Self::with_program("notify-send") }
}

impl Notifier {
    pub fn with_program(program: impl Into<OsString>) -> Self { Self { program: program.into(), seen: None } }

    /// Compares the state with the one of the last call; the first call only keeps it. `shown` says whether a window
    /// shows the crew: then the user knows already.
    pub fn observe(&mut self, store: &Store, session: &str, state: State, shown: impl FnOnce() -> bool) -> Result<()> {
        if self.seen.replace(state).is_none_or(|before| before == state) { return Ok(()); }
        let text = match state {
            State::NeedsYou | State::Asks => "needs you",
            State::Idle if db::last_is(&store.conn, session, Kind::Answer)? => "has answered",
            State::Idle if db::last_is(&store.conn, session, Kind::Error)? => "has failed",
            // A pause by the user writes no notice.
            State::Paused if db::last_is(&store.conn, session, Kind::Notice)? => "is paused",
            _ => return Ok(()),
        };
        if !shown() {
            let def = db::definition(&store.conn, session)?;
            let who = if def.solo { def.lead() } else { "frag crew".into() };
            self.send(&format!("{who} {text}"), &store.session(session)?.title);
        }
        Ok(())
    }

    /// Runs the program on its own thread. A missing program or a failure is ignored.
    fn send(&self, title: &str, body: &str) {
        let (program, title, body) = (self.program.clone(), title.to_owned(), body.to_owned());
        let _ = std::thread::Builder::new().name("frag-notify".into()).spawn(move || {
            let _ = Command::new(program).args(["--app-name=frag", "--", &title, &body])
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
        });
    }
}
