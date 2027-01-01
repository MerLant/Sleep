//! What the client tells: what the user sees and does now.

use std::collections::BTreeMap;
use std::sync::Arc;

/// What the user sees. Ids are the server's.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct State {
    /// Address of the server, as the user has typed it.
    pub server: String,
    /// The user. `None` until they have signed in.
    pub me: Option<i64>,
    pub people: Vec<Person>,
    pub rooms: Vec<Channel>,
    pub topics: Vec<Channel>,
    /// The room the user is in or joining.
    pub room: Option<i64>,
    /// Others can hear the user.
    pub connected: bool,
    pub muted: bool,
    pub deafened: bool,
    /// The topic that is open, and the messages of it that are loaded.
    pub topic: Option<i64>,
    pub messages: Arc<[Message]>,
    /// Whose [stream](crate::stream::Incoming) the user gets, by whichever plugin.
    pub watching: Option<i64>,
    /// No page covers the [stage](crate::ui::Place::Stage).
    pub stage: bool,
    /// Which of the plugin's own pages is open.
    pub page: Option<String>,
    /// Whether the others get the plugin's [stream](crate::stream::Outgoing).
    pub streaming: bool,
    /// The plugin's own nodes that the user has added, now or before.
    pub nodes: Vec<Node>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub id: i64,
    pub name: String,
    pub online: bool,
    pub voice: Option<Voice>,
}

/// Somebody who is in a room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Voice {
    pub room: i64,
    pub speaking: bool,
    pub muted: bool,
    pub deafened: bool,
    /// Others in the room can get a [stream](crate::stream::Stream::receive) of theirs.
    pub sharing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub id: i64,
    pub author: i64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub id: String,
    /// Whether it is among the user's nodes now.
    pub on: bool,
    /// Of every parameter, by id.
    pub values: BTreeMap<String, f32>,
}

impl State {
    /// The plugin's node with this id. If the user has added it more than once, the first.
    pub fn node(&self, id: &str) -> Option<&Node> {
        let mut all = self.nodes.iter().filter(|n| n.id == id);
        all.clone().find(|n| n.on).or_else(|| all.next())
    }
}
