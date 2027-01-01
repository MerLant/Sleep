//! One stay in a voice channel: the WebRTC peer, audio devices, the outgoing
//! screen share and the incoming one.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use anyhow::Result;
use sleep_media_audio::{AudioEngine, AudioEvent, Nodes, ScreenEncoder};
use sleep_media_core::{EncodedFrame, Peer, PeerCommand, PeerEvent};
use sleep_plugin::stream::{FIRST_BITRATE, Feed, Media};
use sleep_plugin_host::viewer::Viewer;
use sleep_protocol::{ChannelId, TrackInfo, TrackKind, UserId};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tracing::{info, warn};

use crate::backend::Update;

/// Queued access units are bounded: stale video is useless.
const DECODE_QUEUE: usize = 30;

pub struct Voice {
    pub channel: ChannelId,
    /// Known once the server has answered.
    pub session: Option<u64>,
    peer: UnboundedSender<PeerCommand>,
    audio: Option<AudioEngine>,
    tracks: HashMap<String, TrackInfo>,
    stream: Option<Streaming>,
    watching: Option<Watching>,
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

struct Watching {
    user: UserId,
    plugin: &'static str,
    units: SyncSender<Unit>,
}

struct Unit {
    frame: EncodedFrame,
    keyframe: bool,
    contiguous: bool,
}

/// What the user should know, in a room or without one.
fn tell(updates: &UnboundedSender<Update>, event: AudioEvent) {
    let _ = match event {
        AudioEvent::DeviceError(e) => updates.send(Update::Notice(format!("Звук: {e}"))),
        AudioEvent::NodeError(e) => updates.send(Update::Notice(format!("Отключилось: {e}"))),
        AudioEvent::Meters(meters) => updates.send(Update::Meters(meters)),
        _ => Ok(()),
    };
}

/// The user listens to themself without being in a room.
pub fn alone(audio: sleep_media_audio::Settings, updates: UnboundedSender<Update>) -> Result<AudioEngine> {
    Ok(AudioEngine::start(audio, move |e| tell(&updates, e))?)
}

impl Voice {
    /// Returns the session and the SDP offer for the server. Peer events go
    /// to `on_event`, called on a tokio task.
    pub fn start(
        server: SocketAddr,
        channel: ChannelId,
        audio: sleep_media_audio::Settings,
        updates: UnboundedSender<Update>,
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
                let _ = to_ui.send(Update::Speaking { user, speaking });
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
            watching: None,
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
        match (track.kind, &self.audio) {
            (TrackKind::Screen, _) => {
                if let Some(watching) = &self.watching
                    && watching.user == user
                    && watching.units.try_send(Unit { frame, keyframe, contiguous }).is_err()
                {
                    // Too slow to keep up; the decoder resumes at a keyframe.
                    let _ = self.peer.send(PeerCommand::RequestKeyframe(mid.to_owned()));
                }
            }
            (TrackKind::Voice, Some(audio)) => audio.play(user.0, frame.time, frame.data),
            (TrackKind::Sounds, Some(audio)) => audio.play_sounds(user.0, frame.time, frame.data),
            (TrackKind::ScreenSound, Some(audio)) if self.watched() == Some(user) => {
                audio.play_screen(frame.time, frame.data)
            }
            _ => {}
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

    /// Feeds `user`'s screen to the viewer.
    pub fn watch(&mut self, user: UserId, viewer: Viewer) -> Result<()> {
        let mid =
            self.tracks.values().find(|t| t.user_id == user && t.kind == TrackKind::Screen).map(|t| t.mid.clone());
        let (units, queue) = sync_channel(DECODE_QUEUE);
        let (peer, plugin) = (self.peer.clone(), viewer.plugin());
        std::thread::Builder::new().name("video-decode".into()).spawn(move || {
            decode(&queue, viewer, || {
                if let Some(mid) = &mid {
                    let _ = peer.send(PeerCommand::RequestKeyframe(mid.clone()));
                }
            });
        })?;
        self.watching = Some(Watching { user, plugin, units });
        Ok(())
    }

    pub fn stop_watching(&mut self) {
        self.watching = None;
        if let Some(audio) = &self.audio {
            audio.stop_screen();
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

    /// Whose screen we watch.
    pub fn watched(&self) -> Option<UserId> {
        self.watching.as_ref().map(|w| w.user)
    }

    /// The plugin that shows somebody's screen.
    pub fn watch_plugin(&self) -> Option<&'static str> {
        self.watching.as_ref().map(|w| w.plugin)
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

fn decode(units: &Receiver<Unit>, mut viewer: Viewer, request_keyframe: impl Fn()) {
    let mut synced = false;
    let mut asked: Option<Instant> = None;
    while let Ok(unit) = units.recv() {
        if unit.keyframe {
            synced = true;
        } else if !unit.contiguous {
            synced = false;
        }
        if synced && let Err(e) = viewer.decode(&unit.frame.data, unit.frame.time) {
            warn!("video: {e}");
            synced = false;
        }
        if !synced && asked.is_none_or(|t| t.elapsed() > Duration::from_millis(500)) {
            asked = Some(Instant::now());
            request_keyframe();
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
        let mut voice = Voice { channel, session: None, peer, audio: None, tracks, stream: None, watching: None };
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
}
