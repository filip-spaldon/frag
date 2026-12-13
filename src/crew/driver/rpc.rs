use super::{START_TIMEOUT, child_event, control_read};
use super::process::{Item, JsonChild};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::process::Command;
use std::time::{Duration, Instant};

pub(super) struct Rpc {
    pub child: JsonChild,
    next_id: u64,
    jsonrpc: bool,
    backlog: VecDeque<Item>,
    /// Drops `session/update` frames: a loaded session replays its whole history.
    pub replaying: bool,
}

impl Rpc {
    pub fn spawn(command: &mut Command, jsonrpc: bool) -> Result<Self> {
        Ok(Self { child: JsonChild::spawn(command)?, next_id: 0, jsonrpc, backlog: VecDeque::new(), replaying: false })
    }

    fn send(&mut self, mut value: Value) -> Result<()> {
        if self.jsonrpc { value["jsonrpc"] = json!("2.0"); }
        self.child.send(&value)
    }

    pub fn request(&mut self, method: &str, params: Value) -> Result<u64> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"id":id,"method":method,"params":params}))?;
        Ok(id)
    }

    pub fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let message = if params.is_null() { json!({"method":method}) } else { json!({"method":method,"params":params}) };
        self.send(message)
    }

    pub fn reply(&mut self, id: &Value, result: Value) -> Result<()> {
        self.send(json!({"id":id,"result":result}))
    }

    pub fn reject(&mut self, id: &Value, code: i32, message: &str) -> Result<()> {
        self.send(json!({"id":id,"error":{"code":code,"message":message}}))
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.call_timeout(method, params, START_TIMEOUT)
    }

    pub fn call_timeout(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.request(method, params)?;
        let deadline = Instant::now() + timeout;
        loop {
            let item = control_read(&mut self.child, deadline)
                .with_context(|| format!("{method} timed out"))?;
            match &item {
                Item::Json(frame) if frame["id"] == id && frame.get("method").is_none() => {
                    ensure!(frame.get("error").is_none(), "{method} rejected: {}", frame["error"]["message"]);
                    return frame.get("result").cloned().with_context(|| format!("{method} returned no result"));
                }
                Item::Json(frame) if self.replaying && frame["method"] == "session/update" && frame.get("id").is_none() => {}
                Item::Json(_) => {
                    ensure!(self.backlog.len() < 1024, "{method} returned too many interleaved frames");
                    self.backlog.push_back(item);
                }
                _ => {
                    // Keep the exit queued: the driver's next poll reports it too.
                    self.backlog.push_back(item.clone());
                    bail!("{method}: {:?}", child_event(item));
                }
            }
        }
    }

    pub fn poll(&mut self) -> Option<Item> { self.backlog.pop_front().or_else(|| self.child.try_poll()) }
}
