//! One stay in a voice channel: the WebRTC peer, the sound of everybody, and the pictures that
//! plugins send and get.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Result;
use sleep_media_audio::graph::{Graph, Slot};
use sleep_media_audio::{AudioEngine, Player};
use sleep_media_core::{EncodedFrame, Mid, Peer, PeerCommand, PeerEvent};
use sleep_plugin::sound::{self, Role};
use sleep_plugin::stream::{FIRST_BITRATE, Feed, Media, Picture, Received, Sink};
use sleep_protocol::{ChannelId, Track, TrackInfo, TrackSpec, UserId};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tracing::info;

use crate::codecs;

pub struct Voice {
    pub channel: ChannelId,
    /// Known once the server has answered.
    pub session: Option<u64>,
    peer: UnboundedSender<PeerCommand>,
    /// The devices, if there are any.
    pub audio: Option<Arc<AudioEngine>>,
    me: UserId,
    /// Ours and those of the others.
    tracks: HashMap<Mid, Track>,
    /// What leaves the sound graph: a track for every exit, named after its node.
    exits: Vec<TrackSpec>,
    streams: Vec<Streaming>,
    demand: Demand,
    /// What our connection takes, once that is known, while there are streams.
    uplink: Option<u64>,
    /// In the order in which they were asked for.
    receiving: Vec<Receiving>,
    /// What the others send and is no picture.
    players: HashMap<Mid, Player>,
}

/// Kept free of pictures for every exit, in bits per second: enough for good music.
const EXIT: u64 = 128_000;

/// On which track something travels, as soon as the server has made room for it.
type Lane = Arc<Mutex<Option<Mid>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a plugin shows to the others.
struct Streaming {
    spec: TrackSpec,
    feed: Feed,
    lane: Lane,
    /// Slow viewers do not bring the bitrate below that.
    least: Arc<AtomicU32>,
    /// What the slowest viewer takes.
    viewers: u32,
}

/// All that our connection takes, unless a viewer takes less.
fn allowed_bitrate(ours: u32, viewers: u32, least: u32) -> u32 {
    ours.min(viewers.max(least))
}

/// What all streams would like to have together, in bits per second.
#[derive(Clone)]
struct Demand {
    peer: UnboundedSender<PeerCommand>,
    streams: Arc<Mutex<HashMap<String, u64>>>,
}

impl Demand {
    fn set(&self, stream: &str, bitrate: Option<u64>) {
        let mut streams = lock(&self.streams);
        match bitrate {
            Some(bitrate) => streams.insert(stream.to_owned(), bitrate),
            None => streams.remove(stream),
        };
        let _ = self.peer.send(PeerCommand::DesiredBitrate(streams.values().sum()));
    }
}

/// What a plugin gets of somebody.
struct Receiving {
    user: UserId,
    name: String,
    sink: Sink,
    lane: Lane,
}

impl Voice {
    /// Without sound devices: nothing but streams, and whatever is to be sent goes to `peer`.
    pub fn new(channel: ChannelId, me: UserId, peer: UnboundedSender<PeerCommand>) -> Self {
        let demand = Demand { peer: peer.clone(), streams: Arc::default() };
        Self {
            channel,
            session: None,
            peer,
            audio: None,
            me,
            tracks: HashMap::new(),
            exits: vec![],
            streams: vec![],
            demand,
            uplink: None,
            receiving: vec![],
            players: HashMap::new(),
        }
    }

    /// Returns the session, and for the server the SDP offer and the tracks in it. Peer events
    /// go to `on_event`, called on a tokio task.
    pub fn start(
        server: SocketAddr,
        channel: ChannelId,
        graph: &Graph,
        me: UserId,
        mut on_event: impl FnMut(PeerEvent) + Send + 'static,
    ) -> Result<(Self, String, BTreeMap<String, TrackSpec>)> {
        let (peer, offer, own) = Peer::connect(server)?;
        let (peer_tx, commands) = unbounded_channel();
        let (event_tx, mut events) = unbounded_channel();
        tokio::spawn(peer.run(commands, event_tx));
        tokio::spawn(async move {
            while let Some(e) = events.recv().await {
                on_event(e);
            }
        });

        let mut new = Self::new(channel, me, peer_tx);
        new.set_exits(graph);
        let mut tracks = BTreeMap::new();
        if let Some(first) = new.exits.first() {
            new.tracks.insert(own, Track { user_id: me, name: first.name.clone() });
            tracks.insert(own.to_string(), first.clone());
        }
        Ok((new, offer, tracks))
    }

    pub fn answered(&mut self, session: u64, sdp: String, turn: Option<sleep_protocol::Turn>) {
        self.session = Some(session);
        let _ = self.peer.send(PeerCommand::Answer(sdp));
        if let Some(sleep_protocol::Turn { addresses, username, password }) = turn {
            let _ = self.peer.send(PeerCommand::Turn { addresses, username, password });
        }
    }

    pub fn offered(&mut self, sdp: String, tracks: Vec<TrackInfo>) {
        let named = |t: TrackInfo| (Mid::from(t.mid.as_str()), t);
        let infos: HashMap<_, _> = tracks.into_iter().map(named).collect();
        let tracks: HashMap<_, _> = infos.iter().map(|(mid, t)| (*mid, t.track.clone())).collect();
        if let Some(audio) = &self.audio {
            self.players.retain(|mid, _| tracks.get(mid) == self.tracks.get(mid));
            for (mid, t) in tracks.iter().filter(|(_, t)| t.user_id != self.me) {
                if !self.players.contains_key(mid) && self.received(t.user_id, &t.name).is_none() {
                    let player = audio.player(t.user_id.0, infos[mid].note.clone());
                    self.players.insert(*mid, player);
                }
            }
        }
        self.tracks = tracks;
        // Before anything is sent on them.
        let _ = self.peer.send(PeerCommand::Offer(sdp));
        for s in &self.streams {
            let mid = self.mid(self.me, &s.spec.name);
            if std::mem::replace(&mut *lock(&s.lane), mid) != mid {
                // What was sent before has gone nowhere.
                s.feed.request_keyframe();
            }
        }
        for r in &self.receiving {
            *lock(&r.lane) = self.mid(r.user, &r.name);
        }
    }

    fn mid(&self, user: UserId, name: &str) -> Option<Mid> {
        let mut all = self.tracks.iter();
        all.find(|(_, t)| (t.user_id, t.name.as_str()) == (user, name)).map(|(mid, _)| *mid)
    }

    pub fn sound(&self, mid: Mid, frame: EncodedFrame) {
        if let Some(player) = self.players.get(&mid) {
            player.play(frame.time, frame.data);
        }
    }

    pub fn picture(&self, mid: Mid, frame: EncodedFrame, contiguous: bool, keyframe: bool) {
        let Some(Track { user_id: user, name }) = self.tracks.get(&mid) else { return };
        if let Some(r) = self.received(*user, name) {
            let EncodedFrame { time, data } = frame;
            r.sink.send(Received::Picture(Picture { time, data, keyframe, contiguous }));
        }
    }

    fn received(&self, user: UserId, name: &str) -> Option<&Receiving> {
        self.receiving.iter().find(|r| (r.user, r.name.as_str()) == (user, name))
    }

    /// A packet from one of our exits.
    pub fn send(&self, exit: &str, time: u64, data: Arc<[u8]>) {
        if let Some(spec) = self.exits.iter().find(|s| s.name == exit)
            && let Some(mid) = self.mid(self.me, exit)
        {
            let _ = self.peer.send(PeerCommand::Send(mid, codecs::for_rtc(spec.codec), EncodedFrame { time, data }));
        }
    }

    /// Returns whether we [publish](Self::published) something else now.
    pub fn set_exits(&mut self, graph: &Graph) -> bool {
        let spec = |(slot, out): (&Slot, &sound::Exit)| {
            let codec = codecs::audio(out.codec);
            let name = &slot.id;
            let on_request = out.on_request.is_some_and(|p| p.repair(slot.values.get(p.id).copied()) != 0.);
            let mut sources = graph.sources(name).filter(|e| matches!(e.role, Role::Source(_)));
            let group = sources.next().filter(|_| on_request && sources.next().is_none()).map(|e| e.id.to_owned());
            TrackSpec { note: graph.note(name), name: name.clone(), codec, on_request, group }
        };
        let new: Vec<_> = graph.exits().map(spec).collect();
        if self.exits == new {
            return false;
        }
        self.exits = new;
        self.adapt();
        true
    }

    /// What this user streams under this name goes to a plugin. Without a sink that is over.
    pub fn receive(&mut self, user: UserId, name: String, sink: Option<Sink>) {
        self.receiving.retain(|r| (r.user, &r.name) != (user, &name));
        let Some(sink) = sink else { return };
        let lane = Lane::new(Mutex::new(self.mid(user, &name)));
        let (peer, to) = (self.peer.clone(), lane.clone());
        sink.attach(move || {
            if let Some(mid) = *lock(&to) {
                let _ = peer.send(PeerCommand::RequestKeyframe(mid));
            }
        });
        self.receiving.push(Receiving { user, name, sink, lane });
    }

    pub fn paused(&self, track: &Track, paused: bool) {
        if let Some(r) = self.received(track.user_id, &track.name) {
            r.sink.send(Received::Paused(paused));
        }
    }

    /// Sends what comes from a plugin to the others, under a name that is new.
    pub fn stream(&mut self, spec: TrackSpec, feed: Feed) {
        let (lane, least) = (Lane::default(), Arc::new(AtomicU32::default()));
        let (peer, to, codec) = (self.peer.clone(), lane.clone(), codecs::for_rtc(spec.codec));
        let send = move |time, data| {
            if let Some(mid) = *lock(&to) {
                let _ = peer.send(PeerCommand::Send(mid, codec, EncodedFrame { time, data }));
            }
        };
        let (demand, floor, name) = (self.demand.clone(), least.clone(), spec.name.clone());
        feed.attach(move |media| match media {
            Media::Needs(needs) => {
                info!("streaming {name} with up to {} kbit/s", needs.most / 1000);
                floor.store(needs.least, Ordering::Relaxed);
                demand.set(&name, Some(needs.most.into()));
            }
            Media::Picture { time, data } => send(time, data.into()),
        });
        self.streams.push(Streaming { spec, feed, lane, least, viewers: u32::MAX });
        self.adapt();
    }

    pub fn stop_streaming(&mut self, name: &str) {
        if let Some(i) = self.streams.iter().position(|s| s.spec.name == name) {
            // Nothing comes after this.
            drop(self.streams.remove(i));
            self.demand.set(name, None);
            if self.streams.is_empty() {
                self.uplink = None;
            }
            self.adapt();
        }
    }

    /// All that the others can get from us.
    pub fn published(&self) -> Vec<TrackSpec> {
        self.exits.iter().chain(self.streams.iter().map(|s| &s.spec)).cloned().collect()
    }

    fn stream_on(&mut self, mid: Mid) -> Option<&mut Streaming> {
        self.streams.iter_mut().find(|s| *lock(&s.lane) == Some(mid))
    }

    pub fn keyframe_requested(&mut self, mid: Mid) {
        if let Some(s) = self.stream_on(mid) {
            s.feed.request_keyframe();
        }
    }

    pub fn bandwidth(&mut self, bps: u64) {
        if !self.streams.is_empty() {
            self.uplink = Some(bps);
            self.adapt();
        }
    }

    /// The server repeats it every second.
    pub fn viewer_limit(&mut self, mid: Mid, bps: u64) {
        if let Some(s) = self.stream_on(mid) {
            s.viewers = u32::try_from(bps).unwrap_or(u32::MAX);
            self.adapt();
        }
    }

    /// All pictures get the same share of our connection.
    fn adapt(&self) {
        let count = self.streams.len() as u64;
        let share = |bps: u64| {
            // Leave room for the exits, retransmissions and packet headers.
            let others = 80_000 + EXIT * self.exits.len() as u64;
            u32::try_from((bps * 85 / 100).saturating_sub(others) / count.max(1)).unwrap_or(u32::MAX)
        };
        for s in &self.streams {
            let ours = self.uplink.map_or(FIRST_BITRATE, share);
            s.feed.set_bitrate(allowed_bitrate(ours, s.viewers, s.least.load(Ordering::Relaxed)));
        }
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        self.streams.clear();
        let _ = self.peer.send(PeerCommand::Close);
    }
}
