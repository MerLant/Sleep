//! What the client tells: what the user sees and does now.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::stream::Codec;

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
    /// Whose [streams](crate::stream::Incoming) the user gets, by whichever plugin, and the
    /// numbers of these.
    pub receiving: Vec<(i64, u64)>,
    /// No page covers the [stage](crate::ui::Place::Stage).
    pub stage: bool,
    /// Which of the plugin's own pages is open.
    pub page: Option<String>,
    /// Whether the others can get a [stream](crate::stream::Outgoing) of the plugin.
    pub streaming: bool,
    /// The plugin's own nodes that the user has added, now or before.
    pub nodes: Vec<Node>,
    /// Between all nodes of the user.
    pub wires: Vec<Wire>,
    /// The user looks at the nodes and wires, which are [`Region::Graph`](crate::ui::Region::Graph).
    pub graph: bool,
}

/// From an output to an input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wire {
    pub from: Port,
    pub to: Port,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    /// Its id in the graph: that of its [kind](crate::sound::Kind::id), and a number if there
    /// are more.
    pub node: String,
    /// From 0.
    pub number: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub id: i64,
    pub name: String,
    pub online: bool,
    pub voice: Option<Voice>,
}

/// Somebody who is in a room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Voice {
    pub room: i64,
    pub speaking: bool,
    pub muted: bool,
    pub deafened: bool,
    /// The oldest first. Others in the room can [get](crate::stream::Stream::receive) them.
    pub streams: Vec<Stream>,
    /// Notes of audio tracks they send (`""` for voice).
    pub audio: Vec<String>,
}

/// Pictures that somebody sends to the room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    /// Unlike all others of this person.
    pub number: u64,
    pub codec: Codec,
    /// What the plugin that sends it wants others to know, in words of its own.
    pub note: String,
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
    /// Whether it is among the user's nodes now, and wired up to where sound ends.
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
