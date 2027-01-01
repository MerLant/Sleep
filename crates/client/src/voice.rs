//! One stay in a voice channel: the WebRTC peer, audio devices, and the streams that plugins
//! send and get.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use anyhow::Result;
use sleep_media_audio::{AudioEngine, AudioEvent, Nodes, ScreenEncoder, StreamPlayer};
use sleep_media_core::{EncodedFrame, Peer, PeerCommand, PeerEvent};
use sleep_plugin::stream::{Ask, FIRST_BITRATE, Feed, Media, Picture, Received, Sink};
use sleep_protocol::{ChannelId, TrackInfo, TrackKind, UserId};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tracing::info;

use crate::backend::{Incoming, Update};

pub struct Voice {
    pub channel: ChannelId,
    /// Known once the server has answered.
    pub session: Option<u64>,
    peer: UnboundedSender<PeerCommand>,
    audio: Option<AudioEngine>,
    tracks: HashMap<String, TrackInfo>,
    stream: Option<Streaming>,
    receiving: Option<Receiving>,
}

/// What a plugin shows to the others.
struct Streaming {
    feed: Feed,
    /// Slow viewers do not bring the bitrate below that.
    least: Arc<AtomicU32>,
    /// What our connection takes, and what the slowest viewer takes.
    ours: u32,
    viewers: u32,
}

impl Streaming {
    fn adapt(&self) {
        self.feed.set_bitrate(allowed_bitrate(self.ours, self.viewers, self.least.load(Ordering::Relaxed)));
    }
}

/// All that our connection takes, unless a viewer takes less.
fn allowed_bitrate(ours: u32, viewers: u32, least: u32) -> u32 {
    ours.min(viewers.max(least))
}

/// What a plugin gets of somebody.
struct Receiving {
    user: UserId,
    sink: Sink,
    player: Option<StreamPlayer>,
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
    /// Returns the session and the SDP offer for the server. Peer events go
    /// to `on_event`, called on a tokio task.
    pub fn start(
        server: SocketAddr,
        channel: ChannelId,
        audio: sleep_media_audio::Settings,
        updates: UnboundedSender<Incoming>,
        me: UserId,
        mut on_event: impl FnMut(PeerEvent) + Send + 'static,
    ) -> Result<(Self, String)> {
        let (peer, offer) = Peer::connect(server)?;
        let (peer_tx, commands) = unbounded_channel();
        let (event_tx, mut events) = unbounded_channel();
        tokio::spawn(peer.run(commands, event_tx));
        tokio::spawn(async move {
            while let Some(e) = events.recv().await {
                on_event(e);
            }
        });

        let (to_peer, to_ui) = (peer_tx.clone(), updates.clone());
        let engine = AudioEngine::start(audio, move |e| match e {
            AudioEvent::Packet { time, data } => {
                let _ = to_peer.send(PeerCommand::Audio(EncodedFrame { time, data }));
            }
            AudioEvent::Sounds { time, data } => {
                let _ = to_peer.send(PeerCommand::Sounds(EncodedFrame { time, data }));
            }
            AudioEvent::Speaking { source, speaking } => {
                let user = source.map_or(me, UserId);
                let _ = to_ui.send(Update::Speaking { user, speaking }.into());
            }
            e => tell(&to_ui, e),
        })?;
        let voice = Self {
            channel,
            session: None,
            peer: peer_tx,
            audio: Some(engine),
            tracks: HashMap::new(),
            stream: None,
            receiving: None,
        };
        Ok((voice, offer))
    }

    pub fn answered(&mut self, session: u64, sdp: String, turn: Option<sleep_protocol::Turn>) {
        self.session = Some(session);
        let _ = self.peer.send(PeerCommand::Answer(sdp));
        if let Some(sleep_protocol::Turn { addresses, username, password }) = turn {
            let _ = self.peer.send(PeerCommand::Turn { addresses, username, password });
        }
    }

    pub fn offered(&mut self, sdp: String, tracks: Vec<TrackInfo>) {
        let tracks: HashMap<_, _> = tracks.into_iter().map(|t| (t.mid.clone(), t)).collect();
        if let Some(audio) = &self.audio {
            let still_here = |user| tracks.values().any(|t| t.user_id == user);
            for gone in self.tracks.values().filter(|t| t.kind == TrackKind::Voice && !still_here(t.user_id)) {
                audio.remove(gone.user_id.0);
            }
        }
        self.tracks = tracks;
        let _ = self.peer.send(PeerCommand::Offer(sdp));
    }

    pub fn media(&mut self, mid: &str, frame: EncodedFrame, contiguous: bool, keyframe: bool) {
        let Some(track) = self.tracks.get(mid) else { return };
        let user = track.user_id;
        let receiving = self.receiving.as_ref().filter(|r| r.user == user);
        match track.kind {
            TrackKind::Screen => {
                if let Some(Receiving { sink, .. }) = receiving {
                    let EncodedFrame { time, data } = frame;
                    sink.send(Received::Picture(Picture { time, data, keyframe, contiguous }));
                }
            }
            TrackKind::ScreenSound => {
                if let Some(player) = receiving.and_then(|r| r.player.as_ref()) {
                    player.play(frame.time, frame.data);
                }
            }
            TrackKind::Voice | TrackKind::Sounds => {
                let Some(audio) = &self.audio else { return };
                let play = if track.kind == TrackKind::Voice { AudioEngine::play } else { AudioEngine::play_sounds };
                play(audio, user.0, frame.time, frame.data);
            }
        }
    }

    pub fn nodes(&self) -> Option<Nodes> {
        self.audio.as_ref().map(AudioEngine::nodes)
    }

    pub fn configure_audio(&self, settings: sleep_media_audio::Settings) {
        if let Some(audio) = &self.audio {
            audio.apply(settings);
        }
    }

    /// What this user streams goes to a plugin, and its sound to the speakers.
    pub fn receive(&mut self, from: Option<(UserId, Sink)>) {
        // The old one falls silent before there is another.
        self.receiving = None;
        let Some((user, sink)) = from else { return };
        let player = self.audio.as_ref().map(AudioEngine::stream);
        let gain = player.as_ref().map(StreamPlayer::gain);
        let track = self.tracks.values().find(|t| t.user_id == user && t.kind == TrackKind::Screen);
        let (peer, mid) = (self.peer.clone(), track.map(|t| t.mid.clone()));
        sink.attach(move |ask| match ask {
            Ask::Keyframe => {
                if let Some(mid) = &mid {
                    let _ = peer.send(PeerCommand::RequestKeyframe(mid.clone()));
                }
            }
            Ask::Volume(volume) => {
                if let Some(gain) = &gain {
                    gain(volume);
                }
            }
        });
        self.receiving = Some(Receiving { user, sink, player });
    }

    pub fn paused(&self, user: UserId, paused: bool) {
        if let Some(receiving) = self.receiving.as_ref().filter(|r| r.user == user) {
            receiving.sink.send(Received::Paused(paused));
        }
    }

    /// Sends what comes from a plugin to the others, in place of what they have seen.
    pub fn stream(&mut self, feed: Feed) -> Result<()> {
        self.stop_streaming();
        let mut encoder = ScreenEncoder::new()?;
        let (peer, least) = (self.peer.clone(), Arc::new(AtomicU32::default()));
        let floor = least.clone();
        feed.attach(move |media| {
            let _ = peer.send(match media {
                Media::Needs(needs) => {
                    info!("streaming with up to {} kbit/s", needs.most / 1000);
                    floor.store(needs.least, Ordering::Relaxed);
                    PeerCommand::DesiredScreenBitrate(u64::from(needs.most) + u64::from(ScreenEncoder::BITRATE))
                }
                Media::Picture { time, data } => PeerCommand::Video(EncodedFrame { time, data: data.into() }),
                Media::Sound(samples) => {
                    return encoder.push(samples, Instant::now(), |time, data| {
                        let _ = peer.send(PeerCommand::ScreenSound(EncodedFrame { time, data }));
                    });
                }
            });
        });
        self.stream = Some(Streaming { feed, least, ours: FIRST_BITRATE, viewers: u32::MAX });
        Ok(())
    }

    pub fn stop_streaming(&mut self) {
        if let Some(stream) = self.stream.take() {
            // Nothing comes after this.
            drop(stream);
            let _ = self.peer.send(PeerCommand::DesiredScreenBitrate(0));
        }
    }

    /// Whether there is something for the others to watch.
    pub fn streaming(&self) -> bool {
        self.stream.is_some()
    }

    pub fn keyframe_requested(&mut self) {
        if let Some(s) = &self.stream {
            s.feed.request_keyframe();
        }
    }

    pub fn bandwidth(&mut self, bps: u64) {
        if let Some(s) = &mut self.stream {
            // Leave room for voice, clips, retransmissions and packet headers.
            let others = 128_000 + u64::from(ScreenEncoder::BITRATE);
            s.ours = u32::try_from((bps * 85 / 100).saturating_sub(others)).unwrap_or(u32::MAX);
            s.adapt();
        }
    }

    /// The server repeats it every second.
    pub fn viewer_limit(&mut self, bps: u64) {
        if let Some(s) = &mut self.stream {
            s.viewers = u32::try_from(bps).unwrap_or(u32::MAX);
            s.adapt();
        }
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        self.stop_streaming();
        let _ = self.peer.send(PeerCommand::Close);
        if let Some(audio) = self.audio.take() {
            std::thread::spawn(move || drop(audio));
        }
    }
}

#[cfg(test)]
mod tests {
    use sleep_plugin::Client;
    use sleep_plugin::events::Listener;
    use sleep_plugin::stream::{Action, Needs, Outgoing};

    use super::*;

    #[test]
    fn slow_viewers_get_less_but_not_too_little() {
        assert_eq!(allowed_bitrate(7_000, u32::MAX, 2_000), 7_000);
        assert_eq!(allowed_bitrate(7_000, 3_000, 2_000), 3_000);
        assert_eq!(allowed_bitrate(7_000, 1_000, 2_000), 2_000);
        // Nothing gets more than our own connection takes.
        assert_eq!(allowed_bitrate(1_500, 1_000, 2_000), 1_500);
    }

    /// Both ends of a stream.
    fn start() -> (Outgoing, Feed) {
        let (tx, actions) = std::sync::mpsc::channel();
        let listener = Listener::new(move |a| drop(tx.send(a)));
        let outgoing = Client::new(listener.events(), "".into(), "".into()).stream().start(1);
        let Ok(sleep_plugin::Action::Stream(Action::Start { feed, .. })) = actions.recv() else { panic!("no stream") };
        (outgoing, feed)
    }

    #[test]
    fn a_stream_goes_out_until_it_is_stopped() {
        let (peer, mut sent) = unbounded_channel();
        let (channel, tracks) = (ChannelId(1), HashMap::new());
        let mut voice = Voice { channel, session: None, peer, audio: None, tracks, stream: None, receiving: None };
        let mut sent = || -> Vec<String> {
            let sent = std::iter::from_fn(|| sent.try_recv().ok());
            sent.map(|c| match c {
                PeerCommand::DesiredScreenBitrate(bitrate) => format!("wants {bitrate}"),
                PeerCommand::Video(f) => format!("picture {} at {}", f.data[0], f.time),
                PeerCommand::ScreenSound(f) => format!("sound at {}", f.time),
                _ => "something else".into(),
            })
            .collect()
        };
        let (first, feed) = start();
        first.needs(Needs { most: 1_000_000, least: 400_000 });
        voice.stream(feed).unwrap();
        first.picture(7, &[1]);
        first.sound(&[0.1; 2 * 960]);
        assert_eq!(sent(), ["wants 1128000", "picture 1 at 7", "sound at 0"]);
        assert!(voice.streaming() && first.wants_keyframe());
        voice.bandwidth(1_000_000);
        assert_eq!(first.bitrate(), 594_000);
        voice.viewer_limit(100_000);
        assert_eq!(first.bitrate(), 400_000);
        voice.bandwidth(0);
        assert_eq!(first.bitrate(), 0);

        // Another one takes its place.
        let (second, feed) = start();
        voice.stream(feed).unwrap();
        first.picture(8, &[2]);
        second.picture(9, &[3]);
        assert!(first.is_over() && !second.is_over());
        assert_eq!(sent(), ["wants 0", "wants 128000", "picture 3 at 9"]);
        voice.stop_streaming();
        second.picture(10, &[4]);
        assert!(second.is_over() && !voice.streaming());
        assert_eq!(sent(), ["wants 0"]);
    }

    #[test]
    fn a_plugin_gets_the_stream_of_one_person() {
        let (peer, mut sent) = unbounded_channel();
        let track =
            |mid: &str, user, kind| (mid.to_owned(), TrackInfo { mid: mid.into(), user_id: UserId(user), kind });
        let tracks = [track("a", 1, TrackKind::Screen), track("b", 2, TrackKind::Screen)].into();
        let mut voice =
            Voice { channel: ChannelId(1), session: None, peer, audio: None, tracks, stream: None, receiving: None };
        let (tx, actions) = std::sync::mpsc::channel();
        let listener = Listener::new(move |a| drop(tx.send(a)));
        let client = Client::new(listener.events(), "".into(), "".into());
        let (tx, got) = std::sync::mpsc::channel();
        let incoming = client.stream().receive(2, move |r| drop(tx.send(r)));
        let Ok(sleep_plugin::Action::Stream(Action::Receive { user, sink })) = actions.recv() else {
            panic!("not asked")
        };
        voice.receive(Some((UserId(user), sink)));

        let frame = |n: u8| EncodedFrame { time: n.into(), data: [n].into() };
        voice.media("a", frame(1), true, true);
        voice.media("b", frame(2), false, true);
        voice.paused(UserId(1), true);
        voice.paused(UserId(2), true);
        incoming.request_keyframe();
        assert!(matches!(sent.try_recv(), Ok(PeerCommand::RequestKeyframe(mid)) if mid == "b"));
        voice.receive(None);
        voice.media("b", frame(3), true, true);
        let picture = Picture { time: 2, data: [2].into(), keyframe: true, contiguous: false };
        let expected = [Received::Picture(picture), Received::Paused(true), Received::Ended];
        assert_eq!(got.try_iter().collect::<Vec<_>>(), expected);
        assert!(incoming.is_over());
    }
}
