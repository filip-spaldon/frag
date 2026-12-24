use super::*;
use crate::memory::capture;

const DIGEST_BYTES: usize = 16 * 1024;
const EVENT_BYTES: usize = 2 * 1024;

impl Runner {
    /// The host calls this at Finish or when its idle timer expires. Returns whether it tried a pass.
    pub(crate) fn memory_pass(&mut self) -> Result<bool> {
        if !matches!(self.state, State::Idle | State::Done) || self.busy()
            || self.flow.running().is_some() || self.flow.open().next().is_some() {
            return Ok(false);
        }
        let events = db::events(&self.store.conn, &self.session, self.runtime.memory_through)?;
        let changed = events.iter().any(|event| event.kind == Kind::Undo || event.kind == Kind::Changes
            && event.payload["files"].as_array().is_some_and(|files| !files.is_empty()));
        if !changed { return Ok(false); }

        let mut lines = Vec::new();
        let mut bytes = 0;
        for event in events.iter().rev() {
            let speaker = match event.kind {
                Kind::User => "user",
                Kind::Answer | Kind::Result => event.role.as_deref().unwrap_or(COORDINATOR),
                Kind::Changes | Kind::Undo => "files",
                _ => continue,
            };
            if event.text.trim().is_empty() { continue; }
            let (text, _) = self.scrubber.redact(&event.text);
            let text = &text[..text.floor_char_boundary(EVENT_BYTES)];
            let line = format!("{speaker}: {text}\n");
            bytes += line.len();
            if bytes > DIGEST_BYTES { break; }
            lines.push(line);
        }
        let digest: String = lines.into_iter().rev().collect();
        // Reserve before calling the model: a failed or interrupted pass must not replay.
        self.atomic(|this| {
            this.runtime.memory_through = events.last().context("missing memory events")?.id;
            Ok(())
        })?;
        if let Err(error) = capture::extract_crew(&self.store, &self.paths, &self.session, &digest) {
            let (reason, _) = self.scrubber.redact(&format!("{error:#}"));
            self.event(Entry::new(Kind::Error, &format!("Memory pass failed: {reason}")))?;
        }
        Ok(true)
    }
}
