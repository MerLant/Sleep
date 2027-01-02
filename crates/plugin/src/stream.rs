//! Media tracks (audio or video) that plugins send to the room and receive from others.
//!
//! The client is a plain WebRTC transport: it carries encoded packets and raw network
//! signals (uplink estimate, viewer limit, keyframe requests, pause state) without knowing
//! what the tracks contain.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use crate::{Client, events::Events};

/// Codec of a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    Opus,
    /// Annex B, parameter sets in front of every keyframe. Up to the constrained high profile,
    /// with one reference picture, so that every decoder can take it.
    H264,
    /// Annex B, parameter sets in front of every keyframe. Main profile.
    H265,
    /// As H.265. Main 10 profile.
    H266,
    Vp8,
    Vp9,
    /// A temporal unit: OBUs with their sizes, the sequence header in front of every keyframe.
    Av1,
}

impl Codec {
    pub fn is_video(self) -> bool {
        matches!(self, Self::H264 | Self::H265 | Self::H266 | Self::Vp8 | Self::Vp9 | Self::Av1)
    }
}

/// Description of a track a plugin publishes to a voice room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publish {
    pub room: i64,
    /// Track name. If empty, the client assigns a unique numeric name.
    pub name: String,
    pub codec: Codec,
    /// Only forwarded to participants who subscribe to it. Video must be `true`.
    pub on_request: bool,
    /// Opaque group tag shared by accompanying tracks of the same sender.
    pub group: Option<String>,
    /// Opaque label forwarded to other participants.
    pub note: String,
    /// If set, the UI asks for confirmation with this message before switching rooms.
    pub confirm_leave: Option<String>,
}

/// What a plugin can ask for: see [`Client::stream`].
pub struct Stream<'a>(pub(crate) &'a Client);

pub enum Action {
    /// Publish a track to a room.
    Publish { spec: Publish, feed: Feed },
    /// End the published track with this [id](Feed::id).
    End(u64),
    /// Receive this track of this user.
    Receive { user: i64, track: String, sink: Sink },
    /// Stop receiving the track with this [id](Sink::id).
    Leave(u64),
    /// Update the speaker indicator for `user` (`None` = local user).
    Speaking { user: Option<i64>, speaking: bool },
}

impl Stream<'_> {
    /// Publishes an audio or video track to `spec.room` until the returned handle and all its
    /// clones are dropped.
    pub fn publish(&self, spec: Publish) -> Outgoing {
        let line = Arc::new(Line {
            id: next(),
            uplink: AtomicU64::new(0),
            viewer_limit: AtomicU64::new(0),
            keyframe: AtomicBool::new(false),
            over: AtomicBool::new(false),
            end: Mutex::default(),
        });
        self.0.send_stream(Action::Publish { spec, feed: Feed(line.clone()) });
        Outgoing(Arc::new(Sending { line, client: self.0.clone() }))
    }

    /// Receives one of the [tracks](crate::state::Voice::tracks) of a person in the user's room,
    /// until the result is dropped.
    ///
    /// `get` runs on threads of the client's and must not block. Video tracks begin with a
    /// keyframe.
    pub fn receive(
        &self,
        user: i64,
        track: impl Into<String>,
        mut get: impl FnMut(Received) + Send + 'static,
    ) -> Incoming {
        let pipe = Arc::new_cyclic(|own: &Weak<Pipe>| {
            let (own, client) = (own.clone(), self.0.clone());
            let id = next();
            let mut works = true;
            // Compiled into the plugin, and only there its panics can be caught.
            let get = move |received| {
                if works && catch_unwind(AssertUnwindSafe(|| get(received))).is_err() {
                    works = false;
                    if let Some(pipe) = own.upgrade() {
                        pipe.over.store(true, Relaxed);
                    }
                    client.send_stream(Action::Leave(id));
                    client.ui().redraw();
                }
            };
            Pipe { id, over: AtomicBool::new(false), get: Events::new(Some(Box::new(get))), answer: Events::new(None) }
        });
        self.0.send_stream(Action::Receive { user, track: track.into(), sink: Sink(pipe.clone()) });
        Incoming { pipe, client: self.0.clone() }
    }

    /// Reports whether `user` (`None` = local user) is currently speaking.
    pub fn set_speaking(&self, user: Option<i64>, speaking: bool) {
        self.0.send_stream(Action::Speaking { user, speaking });
    }
}

/// An id for a stream, unlike all others of the plugin.
fn next() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Relaxed)
}

// ---- to the room ----

/// What goes through an [`Outgoing`].
#[derive(Debug, PartialEq)]
pub enum Media<'a> {
    /// Desired bitrate for bandwidth estimation probing, in bits per second.
    DesiredBitrate(u64),
    /// Encoded frame (48 kHz clock for audio, 90 kHz clock for video).
    Packet { time: u64, data: &'a [u8] },
}

struct Line {
    id: u64,
    /// Raw uplink BWE estimate in bps; 0 = unknown.
    uplink: AtomicU64,
    /// Raw REMB limit from the slowest viewer in bps; 0 = unknown / unlimited.
    viewer_limit: AtomicU64,
    keyframe: AtomicBool,
    over: AtomicBool,
    end: Mutex<End>,
}

type Take = Box<dyn FnMut(Media<'_>) + Send>;

#[derive(Default)]
struct End {
    desired: u64,
    take: Option<Take>,
}

impl Line {
    fn end(&self) -> MutexGuard<'_, End> {
        self.end.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, media: Media<'_>) {
        if let Some(take) = &mut self.end().take {
            take(media);
        }
    }
}

/// The plugin's end of a published track, for any thread. Clones are the same track.
#[derive(Clone)]
pub struct Outgoing(Arc<Sending>);

struct Sending {
    line: Arc<Line>,
    client: Client,
}

impl Drop for Sending {
    fn drop(&mut self) {
        self.client.send_stream(Action::End(self.line.id));
    }
}

impl Outgoing {
    /// Tells the WebRTC BWE how many bits per second this track would like to reach.
    pub fn set_desired_bitrate(&self, bps: u64) {
        let mut end = self.0.line.end();
        end.desired = bps;
        if let Some(take) = &mut end.take {
            take(Media::DesiredBitrate(bps));
        }
    }

    /// Sends one encoded packet (48 kHz clock for audio, 90 kHz clock for video).
    pub fn send(&self, time: u64, data: &[u8]) {
        if !data.is_empty() {
            self.0.line.send(Media::Packet { time, data });
        }
    }

    /// Raw estimated uplink capacity in bits per second, once known.
    pub fn uplink_bps(&self) -> Option<u64> {
        let v = self.0.line.uplink.load(Relaxed);
        (v > 0).then_some(v)
    }

    /// Raw bitrate limit reported by the slowest viewer (REMB), in bits per second.
    pub fn viewer_limit_bps(&self) -> Option<u64> {
        let v = self.0.line.viewer_limit.load(Relaxed);
        (v > 0).then_some(v)
    }

    /// Whether a receiver needs a keyframe since this was last called.
    pub fn wants_keyframe(&self) -> bool {
        self.0.line.keyframe.swap(false, Relaxed)
    }

    /// Whether the client has ended this track. It never begins again.
    pub fn is_over(&self) -> bool {
        self.0.line.over.load(Relaxed)
    }
}

/// The client's end of a published track. Dropping it ends the track.
pub struct Feed(Arc<Line>);

impl Feed {
    pub fn id(&self) -> u64 {
        self.0.id
    }

    /// From now on, `take` gets what is sent, on the plugin's threads.
    pub fn attach(&self, mut take: impl FnMut(Media<'_>) + Send + 'static) {
        let mut end = self.0.end();
        if end.desired > 0 {
            take(Media::DesiredBitrate(end.desired));
        }
        end.take = Some(Box::new(take));
        self.request_keyframe();
    }

    pub fn set_uplink(&self, bps: Option<u64>) {
        self.0.uplink.store(bps.unwrap_or(0), Relaxed);
    }

    pub fn set_viewer_limit(&self, bps: Option<u64>) {
        self.0.viewer_limit.store(bps.unwrap_or(0), Relaxed);
    }

    pub fn request_keyframe(&self) {
        self.0.keyframe.store(true, Relaxed);
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.0.over.store(true, Relaxed);
        let take = self.0.end().take.take();
        drop(take);
    }
}

// ---- from the others ----

/// What comes out of an [`Incoming`].
#[derive(Debug, Clone, PartialEq)]
pub enum Received {
    Packet(Packet),
    /// Our connection is too slow for this track, or fast enough again.
    Paused(bool),
    /// The last one: the client has ended it, or never begun.
    Ended,
}

/// An encoded audio or video packet.
#[derive(Debug, Clone, PartialEq)]
pub struct Packet {
    /// On the track's media clock (48 kHz audio, 90 kHz video).
    pub time: u64,
    pub data: Arc<[u8]>,
    pub keyframe: bool,
    /// Nothing between it and the one before was lost.
    pub contiguous: bool,
}

struct Pipe {
    id: u64,
    over: AtomicBool,
    get: Events<Received>,
    /// Asks for a keyframe.
    answer: Events<()>,
}

/// The plugin's end of somebody's track, for any thread. Dropping it ends it.
pub struct Incoming {
    pipe: Arc<Pipe>,
    client: Client,
}

impl Incoming {
    pub fn id(&self) -> u64 {
        self.pipe.id
    }

    /// Asks the sender for a keyframe.
    pub fn request_keyframe(&self) {
        self.pipe.answer.send(());
    }

    /// Whether the client has ended it. It never begins again.
    pub fn is_over(&self) -> bool {
        self.pipe.over.load(Relaxed)
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        self.pipe.get.replace(None);
        self.client.send_stream(Action::Leave(self.pipe.id));
    }
}

/// The client's end of somebody's track. Dropping it ends the track.
pub struct Sink(Arc<Pipe>);

impl Sink {
    pub fn id(&self) -> u64 {
        self.0.id
    }

    /// From now on, `answer` is called whenever the plugin wants a keyframe.
    pub fn attach(&self, mut answer: impl FnMut() + Send + 'static) {
        self.0.answer.replace(Some(Box::new(move |()| answer())));
    }

    pub fn send(&self, received: Received) {
        self.0.get.send(received);
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.0.over.store(true, Relaxed);
        self.0.answer.replace(None);
        self.send(Received::Ended);
    }
}
