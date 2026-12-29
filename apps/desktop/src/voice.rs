//! One stay in a voice channel: the WebRTC peer, audio devices, the outgoing
//! screen share and the incoming one.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use parking_lot::Mutex;
use sleep_media_audio::{AudioEngine, AudioEvent, Player};
use sleep_media_capture::{Capture, Event as CaptureEvent, Target, fit};
use sleep_media_core::{EncodedFrame, Peer, PeerCommand, PeerEvent};
use sleep_media_video::{Decoder, Encoder, EncoderConfig, Frame, Picture, suggested_bitrate};
use sleep_protocol::{ChannelId, TrackInfo, TrackKind, Turn, UserId};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tracing::{info, warn};

use crate::backend::Update;

const MIN_VIDEO_BITRATE: u32 = 500_000;
/// Shown pictures and queued access units are bounded: stale video is useless.
const DECODE_QUEUE: usize = 30;
/// A frame in motion gets few bits. Once the screen is still, the last one is
/// sent this many times more, and the encoder adds the missing detail.
const REFINEMENTS: u32 = 10;

/// The newest decoded picture. The UI takes it; older ones are dropped.
#[derive(Clone, Default)]
pub struct Screen(Arc<Mutex<Option<Picture>>>);

impl Screen {
    pub fn take(&self) -> Option<Picture> {
        self.0.lock().take()
    }
}

pub struct Voice {
    pub channel: ChannelId,
    /// Known once the server has answered.
    pub session: Option<u64>,
    peer: UnboundedSender<PeerCommand>,
    audio: Option<AudioEngine>,
    tracks: HashMap<String, TrackInfo>,
    share: Option<Share>,
    watching: Option<(UserId, SyncSender<Unit>)>,
    screen: Screen,
    updates: UnboundedSender<Update>,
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
        screen: Screen,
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
            screen,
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
                if let Some((user, decoder)) = &self.watching
                    && *user == track.user_id
                    && decoder.try_send(Unit { frame, keyframe, contiguous }).is_err()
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

    /// Starts decoding `user`'s screen; `None` stops.
    pub fn watch(&mut self, user: Option<UserId>) {
        self.watching = None;
        self.screen.take();
        let Some(user) = user else { return };
        let mid =
            self.tracks.values().find(|t| t.user_id == user && t.kind == TrackKind::Screen).map(|t| t.mid.clone());
        let (tx, rx) = sync_channel(DECODE_QUEUE);
        let (peer, screen, updates) = (self.peer.clone(), self.screen.clone(), self.updates.clone());
        let spawned = std::thread::Builder::new().name("video-decode".into()).spawn(move || {
            decode(&rx, &screen, &updates, || {
                if let Some(mid) = &mid {
                    let _ = peer.send(PeerCommand::RequestKeyframe(mid.clone()));
                }
            });
        });
        if spawned.is_ok() {
            self.watching = Some((user, tx));
        }
    }

    pub fn share(&mut self, target: &Target, limits: (u32, u32), fps: u32) -> Result<()> {
        self.stop_share();
        self.share = Some(Share::start(target, limits, fps, self.peer.clone(), self.updates.clone())?);
        Ok(())
    }

    pub fn stop_share(&mut self) {
        if let Some(share) = self.share.take() {
            let _ = self.peer.send(PeerCommand::DesiredVideoBitrate(0));
            // Joins the capture thread, which may be inside a system call.
            std::thread::spawn(move || drop(share));
        }
    }

    pub fn sharing(&self) -> bool {
        self.share.is_some()
    }

    /// The plugin that captures the screen.
    pub fn capture_plugin(&self) -> Option<&'static str> {
        self.share.as_ref().map(|s| s.plugin)
    }

    pub fn keyframe_requested(&self) {
        if let Some(s) = &self.share {
            s.control.keyframe.store(true, Ordering::Relaxed);
        }
    }

    pub fn bandwidth(&self, bps: u64) {
        if let Some(s) = &self.share {
            // Leave room for voice, retransmissions and packet headers.
            let usable = (bps * 85 / 100).saturating_sub(64_000).min(u64::from(u32::MAX));
            s.control.bandwidth.store(usable as u32, Ordering::Relaxed);
        }
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        self.stop_share();
        let _ = self.peer.send(PeerCommand::Close);
        self.screen.take();
        if let Some(audio) = self.audio.take() {
            std::thread::spawn(move || drop(audio));
        }
    }
}

fn decode(units: &Receiver<Unit>, screen: &Screen, updates: &UnboundedSender<Update>, request_keyframe: impl Fn()) {
    let (slot, notify) = (screen.clone(), updates.clone());
    let mut decoder = Decoder::new(move |picture| {
        // Notify only when the UI has consumed the previous picture.
        if slot.0.lock().replace(picture).is_none() {
            let _ = notify.send(Update::Picture);
        }
    });
    let mut synced = false;
    let mut asked: Option<Instant> = None;
    while let Ok(unit) = units.recv() {
        if unit.keyframe {
            synced = true;
        } else if !unit.contiguous {
            synced = false;
        }
        if synced && let Err(e) = decoder.decode(&unit.frame.data, unit.frame.time) {
            warn!("video: {e}");
            synced = false;
        }
        if !synced && asked.is_none_or(|t| t.elapsed() > Duration::from_millis(500)) {
            asked = Some(Instant::now());
            request_keyframe();
        }
    }
}

struct ShareControl {
    keyframe: AtomicBool,
    /// Uplink budget for video, bits per second.
    bandwidth: AtomicU32,
}

struct Share {
    control: Arc<ShareControl>,
    plugin: &'static str,
    /// Dropping it ends the frame channel and with it the encoder thread.
    _capture: Capture,
}

impl Share {
    fn start(
        target: &Target,
        limits: (u32, u32),
        fps: u32,
        peer: UnboundedSender<PeerCommand>,
        updates: UnboundedSender<Update>,
    ) -> Result<Self> {
        let control = Arc::new(ShareControl { keyframe: AtomicBool::new(true), bandwidth: AtomicU32::new(2_000_000) });
        // One frame in flight: a busy encoder skips frames, never lags.
        let (tx, frames) = sync_channel::<Frame>(1);
        let shared = control.clone();
        std::thread::Builder::new()
            .name("video-encode".into())
            .spawn(move || encode(&frames, &shared, limits, fps, &peer))?;
        let capture = Capture::start(target, limits, fps, move |e| match e {
            CaptureEvent::Frame(frame) => {
                let _ = tx.try_send(frame);
            }
            CaptureEvent::Ended(reason) => {
                let _ = updates.send(Update::ShareEnded(reason));
            }
        })
        .map_err(|e| anyhow!(e))?;
        Ok(Self { control, plugin: target.plugin(), _capture: capture })
    }
}

fn encode(
    frames: &Receiver<Frame>,
    control: &ShareControl,
    limits: (u32, u32),
    fps: u32,
    peer: &UnboundedSender<PeerCommand>,
) {
    let start = Instant::now();
    let mut encoder: Option<(Encoder, EncoderConfig, (u32, u32))> = None;
    // Kept so a viewer who joins while the screen is still gets a picture.
    let mut last: Option<Frame> = None;
    let mut refinements = 0;
    loop {
        let fresh = match frames.recv_timeout(Duration::from_millis(50)) {
            Ok(f) => Some(f),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let is_fresh = fresh.is_some();
        let Some(frame) = fresh.or_else(|| last.clone()) else { continue };
        let source = frame.size();

        if encoder.as_ref().is_none_or(|(_, _, s)| *s != source) {
            let (width, height) = fit(source.0, source.1, limits.0, limits.1);
            let wanted = suggested_bitrate(width, height, fps);
            let bitrate = control.bandwidth.load(Ordering::Relaxed).clamp(MIN_VIDEO_BITRATE, wanted);
            let config = EncoderConfig { width, height, fps, bitrate };
            let to_peer = peer.clone();
            let opened = Encoder::new(config, move |p| {
                let _ = to_peer.send(PeerCommand::Video(EncodedFrame { time: p.time, data: p.data }));
            });
            match opened {
                Ok(e) => {
                    info!(
                        "sharing {}x{} as {width}x{height}@{fps}, up to {} kbit/s",
                        source.0,
                        source.1,
                        wanted / 1000
                    );
                    encoder = Some((e, config, source));
                    let _ = peer.send(PeerCommand::DesiredVideoBitrate(u64::from(wanted)));
                }
                Err(e) => return warn!("cannot encode video: {e}"),
            }
        }
        let Some((encoder, config, _)) = &mut encoder else { continue };

        let wanted = suggested_bitrate(config.width, config.height, fps);
        let bitrate = control.bandwidth.load(Ordering::Relaxed).clamp(MIN_VIDEO_BITRATE, wanted);
        if bitrate.abs_diff(config.bitrate) > config.bitrate / 10 {
            config.bitrate = bitrate;
            encoder.set_bitrate(bitrate);
        }

        let keyframe = control.keyframe.swap(false, Ordering::Relaxed);
        if is_fresh {
            refinements = REFINEMENTS;
        }
        if is_fresh || keyframe || refinements > 0 {
            refinements -= u32::from(!is_fresh && refinements > 0);
            last = Some(frame.clone());
            let time = start.elapsed().as_micros() as u64 * 9 / 100;
            if let Err(e) = encoder.encode(frame, time, keyframe) {
                warn!("video encode: {e}");
            }
        }
    }
}
