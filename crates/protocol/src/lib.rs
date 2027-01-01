//! Types shared by the server and every client: REST bodies and the
//! WebSocket signalling protocol. Nothing here does I/O.

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

/// Stays 1 until the first release; the server sends it in [`ServerEvent::Ready`].
pub const PROTOCOL_VERSION: u32 = 1;

pub const MAX_MESSAGE_CHARS: usize = 4000;
pub const MESSAGE_PAGE: u32 = 50;

macro_rules! id {
    ($($name:ident),+) => {$(
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub i64);

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
    )+};
}
id!(UserId, ChannelId, MessageId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    // Declaration order is privilege order.
    Member,
    Admin,
    Owner,
}

impl Role {
    pub fn can_manage_channels(self) -> bool {
        self >= Role::Admin
    }
    pub fn can_manage_messages(self) -> bool {
        self >= Role::Admin
    }
    pub fn can_invite(self) -> bool {
        self >= Role::Admin
    }
    /// Only someone strictly above both the current and the new role may
    /// change it, so an admin cannot promote a peer or demote the owner.
    pub fn can_change_role(self, from: Role, to: Role) -> bool {
        self >= Role::Admin && self > from && self > to
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: UserId,
    pub username: String,
    pub display_name: String,
    pub role: Role,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    Text,
    Voice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub id: ChannelId,
    pub name: String,
    pub kind: ChannelKind,
    pub position: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub channel_id: ChannelId,
    pub author_id: UserId,
    pub content: String,
    /// Unix milliseconds.
    pub created_at: i64,
    pub edited_at: Option<i64>,
}

// ---- REST ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub invite: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthResponse {
    pub token: String,
    pub user: User,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateChannel {
    pub name: String,
    pub kind: ChannelKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameChannel {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageBody {
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetRole {
    pub role: Role,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Invite {
    pub code: String,
    pub uses_left: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

// ---- WebSocket ----

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceState {
    pub user_id: UserId,
    pub channel_id: ChannelId,
    pub muted: bool,
    pub deafened: bool,
    /// What they send into the channel.
    pub tracks: Vec<TrackSpec>,
}

/// The server forwards what it gets, but has to cut it into packets and find the keyframes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Codec {
    Opus,
    H264,
    H265,
    H266,
    Vp8,
    Vp9,
    Av1,
}

impl Codec {
    pub fn is_video(self) -> bool {
        self != Self::Opus
    }
}

/// Names that clients have agreed on. Like all others, they mean nothing to the server.
pub mod track {
    pub const VOICE: &str = "voice";
    /// What someone plays into the channel beside their voice. Apart, so that every listener can
    /// choose its volume.
    pub const SOUNDS: &str = "sounds";
}

/// Something that somebody sends into a voice channel, either sound or video. Nobody has two of
/// the same name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TrackSpec {
    /// Up to the clients.
    pub name: String,
    pub codec: Codec,
    /// Only for those who [subscribe](ClientCommand::VoiceSubscribe). Everybody in the
    /// channel gets the others.
    pub on_request: bool,
    /// Whatever the sender wants the others to know.
    pub note: String,
}

pub const MAX_TRACKS: usize = 16;
pub const MAX_TRACK_NAME: usize = 64;
pub const MAX_TRACK_NOTE: usize = 1024;

impl TrackSpec {
    /// Whether somebody may send all of these at once. Video has to be on request: it costs
    /// too much to be sent to those who do not look.
    pub fn all_valid(tracks: &[Self]) -> bool {
        let fine = |t: &Self| {
            let sizes = (1..=MAX_TRACK_NAME).contains(&t.name.len()) && t.note.len() <= MAX_TRACK_NOTE;
            sizes && (t.on_request || !t.codec.is_video())
        };
        let different: HashSet<_> = tracks.iter().map(|t| &t.name).collect();
        tracks.len() <= MAX_TRACKS && different.len() == tracks.len() && tracks.iter().all(fine)
    }
}

/// Somebody's track.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Track {
    pub user_id: UserId,
    pub name: String,
}

/// Tells on which SDP `mid` a track travels: one of the others to us, or our own to the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackInfo {
    pub mid: String,
    #[serde(flatten)]
    pub track: Track,
}

/// A relay over TCP for networks that let no UDP through. The credentials are
/// valid until the client leaves the voice channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    /// To be tried in this order.
    pub addresses: Vec<SocketAddr>,
    pub username: String,
    pub password: String,
}

/// Client → server.
///
/// Negotiation is glare-free by construction: the client offers exactly once,
/// in `VoiceJoin`, and every later offer comes from the server.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ClientCommand {
    Typing {
        channel_id: ChannelId,
    },
    VoiceJoin {
        channel_id: ChannelId,
        offer: String,
        /// What is sent from the start, by the `mid` in the offer.
        tracks: BTreeMap<String, TrackSpec>,
    },
    VoiceAnswer {
        session: u64,
        answer: String,
    },
    VoiceUpdate {
        muted: bool,
        deafened: bool,
    },
    /// All that we send from now on, with what was there before. The server makes room for
    /// what is new in its next [offer](ServerEvent::VoiceOffer).
    VoicePublish {
        tracks: Vec<TrackSpec>,
    },
    /// All tracks [on request](TrackSpec::on_request) that we want from now on. If our
    /// connection is too slow for them, the last ones have to wait.
    VoiceSubscribe {
        tracks: Vec<Track>,
    },
    VoiceLeave,
}

/// Server → client.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ServerEvent {
    /// Full snapshot. Always the first event on a connection.
    Ready {
        protocol: u32,
        me: UserId,
        users: Vec<User>,
        channels: Vec<Channel>,
        online: Vec<UserId>,
        voice: Vec<VoiceState>,
    },
    UserUpdated {
        user: User,
    },
    Presence {
        user_id: UserId,
        online: bool,
    },
    ChannelCreated {
        channel: Channel,
    },
    ChannelUpdated {
        channel: Channel,
    },
    ChannelDeleted {
        channel_id: ChannelId,
    },
    MessageCreated {
        message: Message,
    },
    MessageUpdated {
        message: Message,
    },
    MessageDeleted {
        channel_id: ChannelId,
        message_id: MessageId,
    },
    Typing {
        channel_id: ChannelId,
        user_id: UserId,
    },
    VoiceUpdated {
        state: VoiceState,
    },
    VoiceLeft {
        user_id: UserId,
    },
    /// Answer to `VoiceJoin`. `session` tags all further media signalling.
    VoiceJoined {
        session: u64,
        channel_id: ChannelId,
        answer: String,
        turn: Option<Turn>,
    },
    /// Server-side renegotiation; `tracks` is the complete current mapping.
    VoiceOffer {
        session: u64,
        offer: String,
        tracks: Vec<TrackInfo>,
    },
    /// Our connection is too slow for this video. We get nothing of it until the connection
    /// is better.
    TrackPaused {
        track: Track,
        paused: bool,
    },
    /// The server dropped our media session.
    VoiceClosed {
        session: u64,
        reason: String,
    },
    Error {
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_changes_need_strictly_higher_rank() {
        use Role::*;
        assert!(Owner.can_change_role(Member, Admin));
        assert!(Owner.can_change_role(Admin, Member));
        assert!(!Admin.can_change_role(Member, Admin));
        assert!(!Admin.can_change_role(Owner, Member));
        assert!(!Owner.can_change_role(Member, Owner));
        assert!(!Member.can_change_role(Member, Member));
    }

    #[test]
    fn tracks_differ_in_name_and_video_is_on_request() {
        let spec =
            |name: &str, codec, on_request| TrackSpec { name: name.into(), codec, on_request, note: String::new() };
        let (audio, video) = (spec("a", Codec::Opus, false), spec("b", Codec::H264, true));
        assert!(TrackSpec::all_valid(&[audio.clone(), video]));
        assert!(!TrackSpec::all_valid(&[audio, spec("a", Codec::Opus, true)]));
        assert!(!TrackSpec::all_valid(&[spec("a", Codec::H264, false)]));
        // Whatever the codec.
        assert!(!TrackSpec::all_valid(&[spec("a", Codec::Vp9, true), spec("a", Codec::Av1, true)]));
        let noted = |size| TrackSpec { note: "x".repeat(size), ..spec("a", Codec::Opus, false) };
        assert!(TrackSpec::all_valid(&[noted(MAX_TRACK_NOTE)]) && !TrackSpec::all_valid(&[noted(MAX_TRACK_NOTE + 1)]));
        for name in [String::new(), "x".repeat(MAX_TRACK_NAME + 1)] {
            assert!(!TrackSpec::all_valid(&[spec(&name, Codec::Opus, false)]));
        }
        let many: Vec<_> = (0..=MAX_TRACKS).map(|n| spec(&n.to_string(), Codec::Opus, false)).collect();
        assert!(!TrackSpec::all_valid(&many) && TrackSpec::all_valid(&many[1..]));
    }

    #[test]
    fn wire_format_is_tagged() {
        let json = serde_json::to_string(&ClientCommand::Typing { channel_id: ChannelId(7) }).unwrap();
        assert_eq!(json, r#"{"op":"typing","channel_id":7}"#);
        let back: ClientCommand = serde_json::from_str(r#"{"op":"voice_leave"}"#).unwrap();
        assert!(matches!(back, ClientCommand::VoiceLeave));
    }
}
