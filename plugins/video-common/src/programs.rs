//! Screen sharing controls. The plugin owns the node and the capture sessions.
use sleep_plugin::sound::Kind;
use std::collections::BTreeMap;
use std::sync::Arc;

/// A program whose sound can be captured.
#[derive(Debug, Clone, PartialEq)]
pub struct App {
    pub id: String,
    pub name: String,
}

/// What to capture. Never the client itself: the others would hear themselves.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Listen {
    /// All that the computer plays, but not the client.
    Everything,
    /// One program, by the `id` of an [`App`].
    App(String),
}

/// What is heard, and how loud: from 1 to 100 percent of what it is on the computer.
pub type Sounds = BTreeMap<Listen, u32>;

pub type OnFailed = Arc<dyn Fn(&Listen, String) + Send + Sync>;
/// Apply a selection. Dropping this callback stops the session.
pub type Listening = Box<dyn FnMut(&Sounds)>;

#[derive(Clone, Copy)]
pub struct Sound {
    pub node: &'static Kind,
    pub apps: fn() -> Result<Vec<App>, String>,
    pub listen: fn(OnFailed) -> Listening,
}
