//! Messages exchanged between client, daemon, listeners and the manager.

use std::collections::BTreeMap;
use std::sync::mpsc::Sender;

use serde::{Deserialize, Serialize};

use super::config::ListenerConfig;
use crate::domain::command::Command;
use crate::domain::mouse::MouseEvent;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub name: String,
    #[serde(default)]
    pub payload: String,
    #[serde(default)]
    pub data: BTreeMap<String, String>,
}

impl Event {
    pub fn new(name: impl Into<String>, payload: impl Into<String>) -> Self {
        Self { name: name.into(), payload: payload.into(), data: BTreeMap::new() }
    }
    pub fn with(mut self, k: &str, v: impl Into<String>) -> Self {
        self.data.insert(k.into(), v.into());
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Request {
    Command(Command),
    /// Inject an event from the outside world (any app can do this via the CLI).
    Emit { event: String, payload: String },
    /// Stream daemon events on the connection.
    Subscribe,
    /// Start an additional listener at runtime.
    Listen(ListenerConfig),
    Reload,
    Quit,
    Ping,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn ok(output: Option<String>) -> Self {
        Self { ok: true, output, error: None }
    }
    pub fn err(e: impl std::fmt::Display) -> Self {
        Self { ok: false, output: None, error: Some(format!("{e:#}")) }
    }
}

/// Everything the daemon's main loop can receive.
pub enum Inbound {
    Request { req: Request, reply: Sender<Response> },
    Event(Event),
    Subscribe(Sender<Event>),
    /// Modifier+mouse drag from the input tap (macOS only).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Mouse(MouseEvent),
    Tick,
}
