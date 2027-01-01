//! One stay in a voice channel: the WebRTC peer, audio devices, and the streams that plugins
//! send and get.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use anyhow::Result;
use sleep_media_audio::{AudioEngine, AudioEvent, Nodes, StreamEncoder, StreamPlayer};
use sleep_media_core::{Codec as Rtc, EncodedFrame, Mid, Peer, PeerCommand, PeerEvent};
use sleep_plugin::stream::{Ask, FIRST_BITRATE, Feed, Media, Picture, Received, Sink};
use sleep_protocol::{ChannelId, Codec, Track, TrackInfo, TrackSpec, UserId, track};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tracing::info;

use crate::backend::{Incoming, Update};
use crate::codecs;

pub struct Voice {
    pub channel: ChannelId,
    /// Known once the server has answered.
    pub session: Option<u64>,
    peer: UnboundedSender<PeerCommand>,
    audio: Option<AudioEngine>,
    me: UserId,
    /// Ours and those of the others.
    tracks: HashMap<Mid, Track>,
    streams: Vec<Streaming>,
    demand: Demand,
    /// What our connection takes, once that is known, while there are streams.
    uplink: Option<u64>,
    /// In the order in which they were asked for.
    receiving: Vec<Receiving>,
}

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
    /// If it is a sound, it goes there.
    player: Option<StreamPlayer>,
    lane: Lane,
}

/// All that we send, with these streams.
pub fn own_tracks(streams: impl Iterator<Item = TrackSpec>) -> Vec<TrackSpec> {
    let always = [track::VOICE, track::SOUNDS];
    let spec = |name: &str| TrackSpec { name: name.into(), codec: Codec::Opus, on_request: false, note: String::new() };
    always.map(spec).into_iter().chain(streams).collect()
}

/// What the user should know, in a room or without one.
fn tell(updates: &UnboundedSender<Incoming>, event: AudioEvent) {
    let _ = match event {
        AudioEvent::DeviceError(e) => updates.send(Update::Notice(format!("Звук: {e}")).into()),
        AudioEvent::NodeError(e) => updates.send(Update::Notice(format!("Отключилось: {e}")).into()),
        AudioEvent::Meters(meters) => updates.send(Update::Meters(meters).into()),
        _ => Ok(()),
    };
}

/// The user listens to themself without being in a room.
pub fn alone(audio: sleep_media_audio::Settings, updates: UnboundedSender<Incoming>) -> Result<AudioEngine> {
    Ok(AudioEngine::start(audio, move |e| tell(&updates, e))?)
}

impl Voice {
    /// Without sound devices: nothing but streams, and whatever is to be sent goes to `peer`.
    pub fn new(channel: ChannelId, me: UserId, peer: UnboundedSender<PeerCommand>) -> Self {
        let demand = Demand { peer: peer.clone(), streams: Arc::default() };
        let (tracks, streams, receiving) = (HashMap::new(), vec![], vec![]);
        Self { channel, session: None, peer, audio: None, me, tracks, streams, demand, uplink: None, receiving }
    }

    /// Returns the session, and for the server the SDP offer and the tracks in it. Peer events
    /// go to `on_event`, called on a tokio task.
    pub fn start(
        server: SocketAddr,
        channel: ChannelId,
        audio: sleep_media_audio::Settings,
        updates: UnboundedSender<Incoming>,
        me: UserId,
        mut on_event: impl FnMut(PeerEvent) + Send + 'static,
    ) -> Result<(Self, String, BTreeMap<String, TrackSpec>)> {
        let (peer, offer, mids) = Peer::connect(server)?;
        let (peer_tx, commands) = unbounded_channel();
        let (event_tx, mut events) = unbounded_channel();
        tokio::spawn(peer.run(commands, event_tx));
        tokio::spawn(async move {
            while let Some(e) = events.recv().await {
                on_event(e);
            }
        });

        // The voice and what goes beside it, which are all there is without streams.
        let [voice, sounds] = mids;
        let tracks = mids.iter().map(Mid::to_string).zip(own_tracks(std::iter::empty())).collect();
        let (to_peer, to_ui) = (peer_tx.clone(), updates.clone());
        let engine = AudioEngine::start(audio, move |e| match e {
            AudioEvent::Packet { time, data } => {
                let _ = to_peer.send(PeerCommand::Send(voice, Rtc::Opus, EncodedFrame { time, data }));
            }
            AudioEvent::Sounds { time, data } => {
                let _ = to_peer.send(PeerCommand::Send(sounds, Rtc::Opus, EncodedFrame { time, data }));
            }
            AudioEvent::Speaking { source, speaking } => {
                let user = source.map_or(me, UserId);
                let _ = to_ui.send(Update::Speaking { user, speaking }.into());
            }
            e => tell(&to_ui, e),
        })?;
        let mut new = Self::new(channel, me, peer_tx);
        new.audio = Some(engine);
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
        let tracks: HashMap<_, _> = tracks.into_iter().map(|t| (Mid::from(t.mid.as_str()), t.track)).collect();
        if let Some(audio) = &self.audio {
            let still_here = |user| tracks.values().any(|t| t.user_id == user);
            for gone in self.tracks.values().filter(|t| t.name == track::VOICE && !still_here(t.user_id)) {
                audio.remove(gone.user_id.0);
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
        let Some(Track { user_id: user, name }) = self.tracks.get(&mid) else { return };
        let play = match name.as_str() {
            track::VOICE => AudioEngine::play,
            track::SOUNDS => AudioEngine::play_sounds,
            _ => {
                let player = self.received(*user, name).and_then(|r| r.player.as_ref());
                return player.into_iter().for_each(|p| p.play(frame.time, frame.data.clone()));
            }
        };
        if let Some(audio) = &self.audio {
            play(audio, user.0, frame.time, frame.data);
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

    pub fn nodes(&self) -> Option<Nodes> {
        self.audio.as_ref().map(AudioEngine::nodes)
    }

    pub fn configure_audio(&self, settings: sleep_media_audio::Settings) {
        if let Some(audio) = &self.audio {
            audio.apply(settings);
        }
    }

    /// What this user streams under this name goes to a plugin, or to the speakers if it is a sound.
    /// Without a sink that is over.
    pub fn receive(&mut self, user: UserId, name: String, sink: Option<Sink>) {
        // The old one falls silent before there is another.
        self.receiving.retain(|r| (r.user, &r.name) != (user, &name));
        let Some(sink) = sink else { return };
        let player = self.audio.as_ref().map(AudioEngine::stream);
        let gain = player.as_ref().map(StreamPlayer::gain);
        let lane = Lane::new(Mutex::new(self.mid(user, &name)));
        let (peer, to) = (self.peer.clone(), lane.clone());
        sink.attach(move |ask| match ask {
            Ask::Keyframe => {
                if let Some(mid) = *lock(&to) {
                    let _ = peer.send(PeerCommand::RequestKeyframe(mid));
                }
            }
            Ask::Volume(volume) => {
                if let Some(gain) = &gain {
                    gain(volume);
                }
            }
        });
        self.receiving.push(Receiving { user, name, sink, player, lane });
    }

    /// All that the server has to send us beside what everybody gets.
    pub fn subscriptions(&self) -> Vec<Track> {
        self.receiving.iter().map(|r| Track { user_id: r.user, name: r.name.clone() }).collect()
    }

    pub fn paused(&self, track: &Track, paused: bool) {
        if let Some(r) = self.received(track.user_id, &track.name) {
            r.sink.send(Received::Paused(paused));
        }
    }

    /// Sends what comes from a plugin to the others, under a name that is new.
    pub fn stream(&mut self, spec: TrackSpec, feed: Feed) -> Result<()> {
        let (lane, least) = (Lane::default(), Arc::new(AtomicU32::default()));
        let (peer, to, codec) = (self.peer.clone(), lane.clone(), codecs::for_rtc(spec.codec));
        let send = move |time, data| {
            if let Some(mid) = *lock(&to) {
                let _ = peer.send(PeerCommand::Send(mid, codec, EncodedFrame { time, data }));
            }
        };
        if spec.codec.is_video() {
            let (demand, floor, name) = (self.demand.clone(), least.clone(), spec.name.clone());
            feed.attach(move |media| match media {
                Media::Needs(needs) => {
                    info!("streaming {name} with up to {} kbit/s", needs.most / 1000);
                    floor.store(needs.least, Ordering::Relaxed);
                    demand.set(&name, Some(needs.most.into()));
                }
                Media::Picture { time, data } => send(time, data.into()),
                Media::Sound(_) => {}
            });
        } else {
            let mut encoder = StreamEncoder::new()?;
            self.demand.set(&spec.name, Some(StreamEncoder::BITRATE.into()));
            feed.attach(move |media| {
                if let Media::Sound(samples) = media {
                    encoder.push(samples, Instant::now(), &send);
                }
            });
        }
        self.streams.push(Streaming { spec, feed, lane, least, viewers: u32::MAX });
        self.adapt();
        Ok(())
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
        own_tracks(self.streams.iter().map(|s| s.spec.clone()))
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
        let count = self.streams.iter().filter(|s| s.spec.codec.is_video()).count() as u64;
        let sounds = (self.streams.len() as u64 - count) * u64::from(StreamEncoder::BITRATE);
        let share = |bps: u64| {
            // Leave room for voice, retransmissions and packet headers.
            let others = 128_000 + sounds;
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
        if let Some(audio) = self.audio.take() {
            std::thread::spawn(move || drop(audio));
        }
    }
}
