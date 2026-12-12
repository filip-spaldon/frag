use anyhow::Result;
use rusqlite::Connection;
use std::collections::HashMap;
use std::ffi::OsString;

/// Why a crew paused last: the `cause` of its latest `paused` event (`budget`, `stall`), if any.
fn pause_cause(db: &Connection, sid: &str) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    let payload: Option<String> = db.query_row("SELECT payload_json FROM crew_events WHERE session_id=?1 AND kind='paused'
        ORDER BY id DESC LIMIT 1", [sid], |r| r.get(0)).optional()?.flatten();
    Ok(payload.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value["cause"].as_str().map(str::to_owned)))
}

/// Desktop notifications for crews that need you, finished, or paused at a budget or a stall. Off unless `[crew] notify = true`.
pub(super) struct Notifier {
    program: OsString,
    seen: Option<HashMap<String, String>>,
}

impl Default for Notifier {
    fn default() -> Self { Self::with_program("notify-send") }
}

impl Notifier {
    pub fn with_program(program: impl Into<OsString>) -> Self {
        Self { program: program.into(), seen: None }
    }

    /// Compares crew states with the last call and sends one notification per crew that changed to
    /// waiting or done, or paused at a budget or a stall. The first call only records the states. Nothing is read or sent
    /// while `enabled` is false.
    pub fn observe(&mut self, db: &Connection, enabled: bool) -> Result<()> {
        if !enabled {
            self.seen = None;
            return Ok(());
        }
        let mut statement = db.prepare("SELECT c.session_id,s.title,c.status FROM crews c JOIN sessions s ON s.id=c.session_id")?;
        let rows: Vec<(String, String, String)> = statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let previous = self.seen.replace(rows.iter().map(|(sid, _, status)| (sid.clone(), status.clone())).collect());
        let Some(previous) = previous else { return Ok(()) };
        for (sid, title, status) in rows {
            if previous.get(&sid) == Some(&status) {
                continue;
            }
            let text = match status.as_str() {
                "waiting" => "needs you",
                "done" => "finished",
                "paused" => match pause_cause(db, &sid)?.as_deref() {
                    Some("budget") => "paused: budget reached",
                    Some("stall") => "paused: stalled",
                    _ => continue,
                },
                _ => continue,
            };
            self.send(&format!("frag crew {text}"), &title);
        }
        Ok(())
    }

    /// Runs the program on its own thread. A missing program or a failure is ignored.
    fn send(&self, title: &str, body: &str) {
        let (program, title, body) = (self.program.clone(), title.to_owned(), body.to_owned());
        let _ = std::thread::Builder::new().name("frag-notify".into()).spawn(move || {
            let _ = std::process::Command::new(program).args(["--app-name=frag", "--", &title, &body])
                .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
                .status();
        });
    }
}
