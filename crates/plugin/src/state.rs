//! What the client tells: what the user sees and does now.

use std::fmt::Display;
use std::sync::Arc;

use crate::i18n::Catalog;
use crate::stream::Codec;

/// What the user sees. Ids are the server's.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct State {
    /// Active UI language tag (e.g. `"en"`, `"ru"`). Empty falls back to `"en"`.
    pub locale: String,
    /// Active translation catalog (merged over `"en"`).
    pub catalog: Catalog,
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
    /// Whose [tracks](crate::stream::Incoming) the user receives, by whichever plugin.
    pub receiving: Vec<(i64, String)>,
    /// No page covers the [stage](crate::ui::Place::Stage).
    pub stage: bool,
    /// Which of the plugin's own pages is open.
    pub page: Option<String>,
    /// Whether this plugin currently publishes at least one track.
    pub streaming: bool,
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
    /// Tracks they publish in the room (audio and video).
    pub tracks: Vec<Track>,
}

/// A track somebody sends to the room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub name: String,
    pub codec: Codec,
    pub on_request: bool,
    pub group: Option<String>,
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

impl State {
    /// Translates `key` using the active catalog, falling back to `key`.
    pub fn t<'a>(&'a self, key: &'a str) -> &'a str {
        self.catalog.t(key)
    }

    /// Translates `key` and substitutes `{name}` placeholders.
    pub fn tf(&self, key: &str, args: &[(&str, &dyn Display)]) -> String {
        self.catalog.tf(key, args)
    }
}
