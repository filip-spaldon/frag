//! Recorded driver events for runner tests. No subprocess or agent home is needed.

use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Script(pub BTreeMap<String, Vec<Vec<DriverEvent>>>);

#[derive(Default)]
pub struct MockDriver {
    turns: VecDeque<Vec<DriverEvent>>,
    events: VecDeque<DriverEvent>,
    native_id: String,
    pending: Option<(RequestId, OwnedRequest)>,
    refused: bool,
}

impl MockDriver {
    pub fn from_script(script: &Script, role: &str, cursor: usize) -> Self {
        Self {
            turns: script.0.get(role).into_iter().flatten().skip(cursor).cloned().collect(),
            native_id: format!("mock-{role}"),
            ..Self::default()
        }
    }
}

impl Driver for MockDriver {
    fn send(&mut self, _: TurnInput) -> Result<()> {
        ensure!(self.events.is_empty() && self.pending.is_none(), "mock turn is still active");
        let events = self.turns.pop_front().context("mock script exhausted")?;
        self.refused = false;
        self.events.push_back(DriverEvent::Ready { native_id: self.native_id.clone() });
        self.events.push_back(DriverEvent::TurnStarted);
        self.events.extend(events);
        if !matches!(self.events.back(), Some(DriverEvent::TurnDone { .. } | DriverEvent::Exited { .. })) {
            self.events.push_back(DriverEvent::TurnDone { text: String::new(), refused: false });
        }
        Ok(())
    }

    fn interrupt(&mut self) -> Result<()> {
        self.events.clear();
        if let Some((id, _)) = self.pending.take() {
            self.events.push_back(DriverEvent::PermissionCancelled { id });
        }
        self.events.push_back(DriverEvent::TurnDone { text: String::new(), refused: self.refused });
        Ok(())
    }

    fn decide(&mut self, id: &RequestId, decision: Decision) -> Result<Decided> {
        let Some((pending, _)) = &self.pending else { anyhow::bail!("no pending mock request") };
        ensure!(pending == id, "unknown mock request {id}");
        if decision == Decision::Ask { return Ok(Decided::Card); }
        let (_, request) = self.pending.take().context("mock request disappeared")?;
        if let Decision::Deny { reason } = decision {
            self.refused = true;
            self.events.push_front(DriverEvent::Refused { what: format!("{:?}", request.kind), reason });
        }
        Ok(Decided::Answered)
    }

    fn set_mode(&mut self, _: Mode) -> Result<Applied> { Ok(Applied::Now) }

    fn background(&mut self) -> Result<Vec<BackgroundTask>> { Ok(Vec::new()) }

    fn stop_background(&mut self, id: &str) -> Result<()> { anyhow::bail!("unknown mock task {id}") }

    fn commands(&mut self) -> Result<Vec<AgentCommand>> { Ok(Vec::new()) }

    fn run_command(&mut self, name: &str, _: &str) -> Result<()> { anyhow::bail!("unknown mock command {name}") }

    fn native_id(&self) -> Option<&str> { Some(&self.native_id) }

    fn poll(&mut self) -> Result<Option<DriverEvent>> {
        if self.pending.is_some() { return Ok(None); }
        let mut event = self.events.pop_front();
        match &mut event {
            Some(DriverEvent::Request { id, request }) => self.pending = Some((id.clone(), request.clone())),
            Some(DriverEvent::TurnDone { refused, .. }) => *refused |= self.refused,
            _ => {}
        }
        Ok(event)
    }

    fn shutdown(self: Box<Self>) -> Result<()> { Ok(()) }
}
