//! One stay in a voice channel: the WebRTC peer, audio devices, the outgoing
//! screen share and the incoming one.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use sleep_media_audio::{AudioEngine, AudioEvent, Player};
use sleep_media_core::{EncodedFrame, Peer, PeerCommand, PeerEvent};
use sleep_media_video::{Request, Share, ShareEvent, Source, Viewer};
use sleep_protocol::{ChannelId, TrackInfo, TrackKind, Turn, UserId};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tracing::{info, warn};

use crate::backend::Update;

/// Until the network has been measured.
const FIRST_VIDEO_BITRATE: u32 = 2_000_000;
/// Queued access units are bounded: stale video is useless.
const DECODE_QUEUE: usize = 30;

pub struct Voice {
    pub channel: ChannelId,
    /// Known once the server has answered.
    pub session: Option<u64>,
    peer: UnboundedSender<PeerCommand>,
    audio: Option<AudioEngine>,
    tracks: HashMap<String, TrackInfo>,
    share: Option<Share>,
    watching: Option<Watching>,
    updates: UnboundedSender<Update>,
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
            AudioEvent::Speaking { source, speaking } => {
                let user = source.map_or(me, UserId);
                let _ = to_ui.send(Update::Speaking { user, speaking });
            }
            AudioEvent::DeviceError(e) => {
                let _ = to_ui.send(Update::Notice(format!("Звук: {e}")));
            }
            AudioEvent::NodeError(e) => {
                let _ = to_ui.send(Update::Notice(format!("Отключилось: {e}")));
            }
        })?;
        let voice = Self {
            channel,
            session: None,
            peer: peer_tx,
            audio: Some(engine),
            tracks: HashMap::new(),
            share: None,
            watching: None,
            updates,
        };
        Ok((voice, offer))
    }

    pub fn answered(&mut self, session: u64, sdp: String, turn: Option<Turn>) {
        self.session = Some(session);
        let _ = self.peer.send(PeerCommand::Answer(sdp));
        if let Some(Turn { addresses, username, password }) = turn {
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
        match track.kind {
            TrackKind::Voice => {
                if let Some(audio) = &self.audio {
                    audio.play(track.user_id.0, frame.time, frame.data);
                }
            }
            TrackKind::Screen => {
                if let Some(watching) = &self.watching
                    && watching.user == track.user_id
                    && watching.units.try_send(Unit { frame, keyframe, contiguous }).is_err()
                {
                    // Too slow to keep up; the decoder resumes at a keyframe.
                    let _ = self.peer.send(PeerCommand::RequestKeyframe(mid.to_owned()));
                }
            }
        }
    }

    pub fn player(&self) -> Option<Player> {
        self.audio.as_ref().map(AudioEngine::player)
    }

    pub fn configure_audio(&self, settings: sleep_media_audio::Settings) {
        if let Some(audio) = &self.audio {
            audio.apply(settings);
        }
    }

    /// Feeds `user`'s screen to the viewer.
    pub fn watch(&mut self, user: UserId, viewer: Viewer) -> Result<()> {
        self.stop_watching();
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
    }

    pub fn share(&mut self, source: &Source, limits: (u32, u32), fps: u32) -> Result<()> {
        self.stop_share();
        let (peer, updates) = (self.peer.clone(), self.updates.clone());
        let request = Request { limits, fps, bitrate: FIRST_VIDEO_BITRATE };
        let share = Share::start(source, request, move |event| match event {
            ShareEvent::Format { width, height, bitrate } => {
                info!("sharing {width}x{height}@{fps}, up to {} kbit/s", bitrate / 1000);
                let _ = peer.send(PeerCommand::DesiredVideoBitrate(bitrate.into()));
            }
            ShareEvent::Packet { time, data, .. } => {
                let _ = peer.send(PeerCommand::Video(EncodedFrame { time, data }));
            }
            ShareEvent::Ended(reason) => {
                warn!("sharing ended: {reason}");
                let _ = updates.send(Update::ShareEnded(reason));
            }
        });
        self.share = Some(share.map_err(|e| anyhow!(e))?);
        Ok(())
    }

    pub fn stop_share(&mut self) {
        if let Some(share) = self.share.take() {
            let _ = self.peer.send(PeerCommand::DesiredVideoBitrate(0));
            // Waits for the capture, which may be inside a system call.
            std::thread::spawn(move || drop(share));
        }
    }

    pub fn sharing(&self) -> bool {
        self.share.is_some()
    }

    /// The plugin that shows our screen.
    pub fn share_plugin(&self) -> Option<&'static str> {
        self.share.as_ref().map(Share::plugin)
    }

    /// The plugin that shows somebody's screen.
    pub fn watch_plugin(&self) -> Option<&'static str> {
        self.watching.as_ref().map(|w| w.plugin)
    }

    pub fn keyframe_requested(&mut self) {
        if let Some(s) = &mut self.share {
            s.request_keyframe();
        }
    }

    pub fn bandwidth(&mut self, bps: u64) {
        if let Some(s) = &mut self.share {
            // Leave room for voice, retransmissions and packet headers.
            let usable = (bps * 85 / 100).saturating_sub(64_000).min(u64::from(u32::MAX));
            s.set_bitrate(usable as u32);
        }
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        self.stop_share();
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
