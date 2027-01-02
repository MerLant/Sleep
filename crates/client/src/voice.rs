//! One stay in a voice channel: the WebRTC peer and the media tracks (audio and video) that
//! plugins publish and receive.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Result;
use sleep_media_core::{EncodedFrame, Mid, Peer, PeerCommand, PeerEvent};
use sleep_plugin::stream::{Feed, Media, Packet, Received, Sink};
use sleep_protocol::{ChannelId, Track, TrackInfo, TrackSpec, UserId};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tracing::info;

use crate::codecs;

pub struct Voice {
    pub channel: ChannelId,
    /// Known once the server has answered.
    pub session: Option<u64>,
    peer: UnboundedSender<PeerCommand>,
    me: UserId,
    /// Ours and those of the others.
    tracks: HashMap<Mid, Track>,
    outgoing: Vec<OutgoingTrack>,
    incoming: Vec<IncomingTrack>,
    demand: Demand,
    uplink: Option<u64>,
}

/// On which track something travels, as soon as the server has made room for it.
type Lane = Arc<Mutex<Option<Mid>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct OutgoingTrack {
    spec: TrackSpec,
    feed: Feed,
    lane: Lane,
}

struct IncomingTrack {
    user: UserId,
    name: String,
    sink: Sink,
    lane: Lane,
}

/// Sum of desired bitrates across all published tracks, for WebRTC BWE probing.
#[derive(Clone)]
struct Demand {
    peer: UnboundedSender<PeerCommand>,
    tracks: Arc<Mutex<HashMap<String, u64>>>,
}

impl Demand {
    fn set(&self, name: &str, bitrate: Option<u64>) {
        let mut tracks = lock(&self.tracks);
        match bitrate {
            Some(bps) if bps > 0 => {
                tracks.insert(name.to_owned(), bps);
            }
            _ => {
                tracks.remove(name);
            }
        }
        let _ = self.peer.send(PeerCommand::DesiredBitrate(tracks.values().sum()));
    }
}

impl Voice {
    pub fn new(channel: ChannelId, me: UserId, peer: UnboundedSender<PeerCommand>) -> Self {
        let demand = Demand { peer: peer.clone(), tracks: Arc::default() };
        Self {
            channel,
            session: None,
            peer,
            me,
            tracks: HashMap::new(),
            outgoing: vec![],
            incoming: vec![],
            demand,
            uplink: None,
        }
    }

    /// Returns the session and the initial SDP offer. All tracks are published via `VoicePublish`.
    pub fn start(
        server: SocketAddr,
        channel: ChannelId,
        me: UserId,
        mut on_event: impl FnMut(PeerEvent) + Send + 'static,
    ) -> Result<(Self, String)> {
        let (peer, offer, _own) = Peer::connect(server)?;
        let (peer_tx, commands) = unbounded_channel();
        let (event_tx, mut events) = unbounded_channel();
        tokio::spawn(peer.run(commands, event_tx));
        tokio::spawn(async move {
            while let Some(e) = events.recv().await {
                on_event(e);
            }
        });
        Ok((Self::new(channel, me, peer_tx), offer))
    }

    pub fn answered(&mut self, session: u64, sdp: String, turn: Option<sleep_protocol::Turn>) {
        self.session = Some(session);
        let _ = self.peer.send(PeerCommand::Answer(sdp));
        if let Some(sleep_protocol::Turn { addresses, username, password }) = turn {
            let _ = self.peer.send(PeerCommand::Turn { addresses, username, password });
        }
    }

    pub fn offered(&mut self, sdp: String, tracks: Vec<TrackInfo>) {
        self.tracks = tracks.into_iter().map(|t| (Mid::from(t.mid.as_str()), t.track)).collect();
        // Before anything is sent on them.
        let _ = self.peer.send(PeerCommand::Offer(sdp));
        for out in &self.outgoing {
            let mid = self.mid(self.me, &out.spec.name);
            if std::mem::replace(&mut *lock(&out.lane), mid) != mid {
                // What was sent before has gone nowhere.
                out.feed.request_keyframe();
            }
        }
        for inc in &self.incoming {
            *lock(&inc.lane) = self.mid(inc.user, &inc.name);
        }
    }

    fn mid(&self, user: UserId, name: &str) -> Option<Mid> {
        self.tracks.iter().find(|(_, t)| (t.user_id, t.name.as_str()) == (user, name)).map(|(mid, _)| *mid)
    }

    /// Forwards any incoming audio or video frame to the plugin receiving that track.
    pub fn media(&self, mid: Mid, frame: EncodedFrame, contiguous: bool, keyframe: bool) {
        let Some(Track { user_id: user, name }) = self.tracks.get(&mid) else { return };
        if let Some(inc) = self.received(*user, name) {
            let EncodedFrame { time, data } = frame;
            inc.sink.send(Received::Packet(Packet { time, data, keyframe, contiguous }));
        }
    }

    fn received(&self, user: UserId, name: &str) -> Option<&IncomingTrack> {
        self.incoming.iter().find(|r| (r.user, r.name.as_str()) == (user, name))
    }

    /// Routes this user's track to a plugin. Without a sink, stops receiving it.
    pub fn receive(&mut self, user: UserId, name: String, sink: Option<Sink>) {
        self.incoming.retain(|r| (r.user, &r.name) != (user, &name));
        let Some(sink) = sink else { return };
        let lane = Lane::new(Mutex::new(self.mid(user, &name)));
        let (peer, to) = (self.peer.clone(), lane.clone());
        sink.attach(move || {
            if let Some(mid) = *lock(&to) {
                let _ = peer.send(PeerCommand::RequestKeyframe(mid));
            }
        });
        self.incoming.push(IncomingTrack { user, name, sink, lane });
    }

    pub fn paused(&self, track: &Track, paused: bool) {
        if let Some(inc) = self.received(track.user_id, &track.name) {
            inc.sink.send(Received::Paused(paused));
        }
    }

    /// Publishes an audio or video track from a plugin.
    pub fn publish(&mut self, spec: TrackSpec, feed: Feed) {
        feed.set_uplink(self.uplink);
        let lane = Lane::default();
        let (peer, to, codec) = (self.peer.clone(), lane.clone(), codecs::for_rtc(spec.codec));
        let (demand, name) = (self.demand.clone(), spec.name.clone());
        feed.attach(move |media| match media {
            Media::DesiredBitrate(bps) => {
                info!("track {name} desires {} kbit/s", bps / 1000);
                demand.set(&name, Some(bps));
            }
            Media::Packet { time, data } => {
                if let Some(mid) = *lock(&to) {
                    let _ = peer.send(PeerCommand::Send(mid, codec, EncodedFrame { time, data: data.into() }));
                }
            }
        });
        self.outgoing.push(OutgoingTrack { spec, feed, lane });
    }

    pub fn unpublish(&mut self, name: &str) {
        if let Some(i) = self.outgoing.iter().position(|s| s.spec.name == name) {
            drop(self.outgoing.remove(i));
            self.demand.set(name, None);
            if self.outgoing.is_empty() {
                self.uplink = None;
            }
        }
    }

    /// All tracks currently published by us.
    pub fn published(&self) -> Vec<TrackSpec> {
        self.outgoing.iter().map(|s| s.spec.clone()).collect()
    }

    fn track_on(&mut self, mid: Mid) -> Option<&mut OutgoingTrack> {
        self.outgoing.iter_mut().find(|s| *lock(&s.lane) == Some(mid))
    }

    pub fn keyframe_requested(&mut self, mid: Mid) {
        if let Some(out) = self.track_on(mid) {
            out.feed.request_keyframe();
        }
    }

    pub fn bandwidth(&mut self, bps: u64) {
        self.uplink = Some(bps);
        for out in &self.outgoing {
            out.feed.set_uplink(Some(bps));
        }
    }

    /// The server repeats it every second.
    pub fn viewer_limit(&mut self, mid: Mid, bps: u64) {
        if let Some(out) = self.track_on(mid) {
            out.feed.set_viewer_limit(Some(bps));
        }
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        self.outgoing.clear();
        let _ = self.peer.send(PeerCommand::Close);
    }
}
