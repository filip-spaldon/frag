use super::*;
use anyhow::{Context, ensure};
use std::collections::{BTreeMap, VecDeque};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Script(pub BTreeMap<Role, Vec<Vec<DriverEvent>>>);

#[derive(Default)]
pub struct MockDriver {
    pub turns: VecDeque<Vec<DriverEvent>>,
    events: VecDeque<DriverEvent>,
    native_id: Option<String>,
}

impl MockDriver {
    pub fn from_script(script: &Script, role: Role, cursor: usize) -> Self {
        Self {
            turns: script.0.get(&role).into_iter().flatten().skip(cursor).cloned().collect(),
            ..Self::default()
        }
    }
}

impl Driver for MockDriver {
    fn send(&mut self, turn: TurnInput) -> Result<()> {
        ensure!(self.events.is_empty(), "mock turn is still active");
        let events = self.turns.pop_front().with_context(|| format!("mock script exhausted for {}", turn.role))?;
        let native_id = turn.native_id.unwrap_or_else(|| format!("mock-{}", turn.role));
        self.native_id = Some(native_id.clone());
        self.events.push_back(DriverEvent::Ready { native_id, model: "mock".into() });
        self.events.extend(events);
        if !matches!(self.events.back(), Some(DriverEvent::TurnDone { .. } | DriverEvent::Exited { .. }
            | DriverEvent::RateLimited { .. } | DriverEvent::Question { .. })) {
            self.events.push_back(DriverEvent::TurnDone { text: String::new(), structured: None });
        }
        Ok(())
    }

    fn steer(&mut self, _: &str) -> Result<bool> { Ok(false) }

    fn interrupt(&mut self) -> Result<()> {
        self.events.clear();
        Ok(())
    }

    fn answer(&mut self, _: RequestId, _: Answer) -> Result<()> { Ok(()) }

    fn set_model(&mut self, _: &str, _: Option<&str>) -> Result<Applied> { Ok(Applied::NextTurn) }

    fn native_id(&self) -> Option<&str> { self.native_id.as_deref() }

    fn poll(&mut self) -> Result<Option<DriverEvent>> { Ok(self.events.pop_front()) }

    fn shutdown(self: Box<Self>) -> Result<()> { Ok(()) }
}
