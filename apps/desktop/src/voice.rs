//! One stay in a voice channel: the WebRTC peer, audio devices, the outgoing
//! screen share and the incoming one.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;
use sleep_media_audio::{AudioEngine, AudioEvent, Player, ScreenEncoder};
use sleep_media_core::{EncodedFrame, Peer, PeerCommand, PeerEvent};
use sleep_media_video::{Listen, Listener, Listening, Request, Share, ShareEvent, SoundEvent, Source, Viewer};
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
    share: Option<Sharing>,
    watching: Option<Watching>,
    updates: UnboundedSender<Update>,
}

/// Our screen. The plugin works on a thread of its own, which stops it once
/// `wishes` is dropped: a system may take long to start or stop a capture.
struct Sharing {
    number: u64,
    /// Those for the picture and for the sound.
    plugins: Vec<&'static str>,
    /// Bits per second of the sound.
    sound: u32,
    wishes: Sender<Wish>,
    started: bool,
    /// Cleared when it is stopped. What the plugin still sends is dropped then.
    live: Arc<Mutex<bool>>,
}

enum Wish {
    Bitrate(u32),
    Keyframe,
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
            AudioEvent::Sounds { time, data } => {
                let _ = to_peer.send(PeerCommand::Sounds(EncodedFrame { time, data }));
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
            TrackKind::Sounds => {
                if let Some(audio) = &self.audio {
                    audio.play_sounds(track.user_id.0, frame.time, frame.data);
                }
            }
            TrackKind::ScreenSound => {
                if let (Some(audio), Some(watching)) = (&self.audio, &self.watching)
                    && watching.user == track.user_id
                {
                    audio.play_screen(frame.time, frame.data);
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
        if let Some(audio) = &self.audio {
            audio.stop_screen();
        }
    }

    /// Returns at once; `on_started` is called when the plugin has started, or has
    /// failed to. `number` tells this share from others. The sound comes later; if
    /// it fails, the user is told, and the picture goes on.
    pub fn share(
        &mut self,
        number: u64,
        source: &Source,
        sound: Option<(Listener, Listen)>,
        limits: (u32, u32),
        fps: u32,
        on_started: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Result<()> {
        self.stop_share();
        let (peer, updates) = (self.peer.clone(), self.updates.clone());
        let request = Request { limits, fps, bitrate: FIRST_VIDEO_BITRATE };
        let live = Arc::new(Mutex::new(true));
        let (wishes, inbox) = channel();
        let sound_bitrate = if sound.is_some() { ScreenEncoder::BITRATE } else { 0 };
        let sharing = Sharing {
            number,
            plugins: [Some(source.plugin()), sound.as_ref().map(|(l, _)| l.plugin())].into_iter().flatten().collect(),
            sound: sound_bitrate,
            wishes,
            started: false,
            live: live.clone(),
        };
        let start_sound = {
            let (peer, updates, live) = (peer.clone(), updates.clone(), live.clone());
            move || sound.and_then(|(listener, listen)| listen_to(listener, listen, peer, updates, live))
        };
        let on_event = move |event| {
            // Held while sending, so that nothing comes after `stop_share`.
            let live = live.lock();
            if !*live {
                return;
            }
            match event {
                ShareEvent::Format { width, height, bitrate } => {
                    info!("sharing {width}x{height}@{fps}, up to {} kbit/s", bitrate / 1000);
                    let _ = peer.send(PeerCommand::DesiredScreenBitrate((bitrate + sound_bitrate).into()));
                }
                ShareEvent::Packet { time, data, .. } => {
                    let _ = peer.send(PeerCommand::Video(EncodedFrame { time, data }));
                }
                ShareEvent::Ended(reason) => {
                    warn!("sharing ended: {reason}");
                    let _ = updates.send(Update::ShareEnded(reason));
                }
            }
        };
        let source = source.clone();
        std::thread::Builder::new().name("video-share".into()).spawn(move || {
            let mut share = match Share::start(&source, request, on_event) {
                Ok(share) => share,
                Err(e) => return on_started(Err(e)),
            };
            on_started(Ok(()));
            let _sound = start_sound();
            for wish in inbox {
                match wish {
                    Wish::Bitrate(bitrate) => share.set_bitrate(bitrate),
                    Wish::Keyframe => share.request_keyframe(),
                }
            }
        })?;
        self.share = Some(sharing);
        Ok(())
    }

    pub fn stop_share(&mut self) {
        if let Some(share) = self.share.take() {
            *share.live.lock() = false;
            let _ = self.peer.send(PeerCommand::DesiredScreenBitrate(0));
        }
    }

    pub fn share_number(&self) -> Option<u64> {
        self.share.as_ref().map(|s| s.number)
    }

    pub fn share_started(&mut self) {
        if let Some(s) = &mut self.share {
            s.started = true;
        }
    }

    /// Whether there is something for the others to watch.
    pub fn sharing(&self) -> bool {
        self.share.as_ref().is_some_and(|s| s.started)
    }

    /// The plugins that show our screen, or are about to.
    pub fn share_plugins(&self) -> &[&'static str] {
        self.share.as_ref().map_or(&[], |s| &s.plugins)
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
        if let Some(s) = &self.share {
            let _ = s.wishes.send(Wish::Keyframe);
        }
    }

    pub fn bandwidth(&mut self, bps: u64) {
        if let Some(s) = &self.share {
            // Leave room for voice, clips, retransmissions and packet headers.
            let usable = (bps * 85 / 100).saturating_sub(128_000 + u64::from(s.sound)).min(u64::from(u32::MAX));
            let _ = s.wishes.send(Wish::Bitrate(usable as u32));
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

/// Sends what these programs play. The user is told if that does not work.
fn listen_to(
    listener: Listener,
    listen: Listen,
    peer: UnboundedSender<PeerCommand>,
    updates: UnboundedSender<Update>,
    live: Arc<Mutex<bool>>,
) -> Option<Listening> {
    let failed = {
        let (updates, live) = (updates, live.clone());
        move |e: String| {
            warn!("sound of the screen: {e}");
            if *live.lock() {
                let _ = updates.send(Update::Notice(format!("Звук демонстрации не передаётся: {e}")));
            }
        }
    };
    let mut encoder = ScreenEncoder::new().map_err(|e| failed(e.to_string())).ok()?;
    let ended = failed.clone();
    let on_event = move |event| match event {
        SoundEvent::Samples(samples) => {
            // Held while sending, so that nothing comes after `stop_share`.
            let live = live.lock();
            if *live {
                encoder.push(&samples, Instant::now(), |time, data| {
                    let _ = peer.send(PeerCommand::ScreenSound(EncodedFrame { time, data }));
                });
            }
        }
        SoundEvent::Ended(reason) => ended(reason),
    };
    listener.start(listen, on_event).map_err(failed).ok()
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
    use std::path::Path;

    use sleep_plugin::export::Exports;
    use sleep_plugin::loader::{self, Plugin};
    use sleep_plugin::sound::{self, Sound};
    use sleep_plugin::video::{self, Sharing, Sink, Video};
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    /// Starts when the test lets it, like a system that asks for permission.
    const SLOW: Video = Video {
        sharing: Some(Sharing {
            sources: || Ok(vec![video::Source { id: "screen".into(), title: String::new() }]),
            start,
        }),
        watch: None,
    };
    static GO: Mutex<Option<Receiver<()>>> = Mutex::new(None);
    static STOPPED: Mutex<Option<Sender<()>>> = Mutex::new(None);

    struct Running;
    impl video::Share for Running {
        fn set_bitrate(&mut self, _: u32) {}
        fn request_keyframe(&mut self) {}
    }
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = STOPPED.lock().as_ref().unwrap().send(());
        }
    }

    fn start(_: video::Request, sink: Sink) -> Result<Box<dyn video::Share>, String> {
        GO.lock().as_ref().unwrap().recv_timeout(WAIT).map_err(|e| e.to_string())?;
        sink.format(640, 360, 1_000_000);
        sink.packet(0, true, &[1]);
        Ok(Box::new(Running))
    }

    /// Plays a tenth of a second at once, or has no permission.
    const LOUD: Sound = Sound {
        apps: || Ok(vec![]),
        start: |listen, sink: sound::Sink| {
            if listen == Listen::Everything {
                return Err("нет доступа".into());
            }
            sink.samples(vec![0.1; 2 * 4800]);
            Ok(Box::new(sink))
        },
    };

    /// Pictures and packets of sound.
    fn packets(sent: &mut UnboundedReceiver<PeerCommand>) -> (usize, usize) {
        let sent: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        let count = |kind: fn(&PeerCommand) -> bool| sent.iter().filter(|c| kind(c)).count();
        (count(|c| matches!(c, PeerCommand::Video(_))), count(|c| matches!(c, PeerCommand::ScreenSound(_))))
    }

    #[test]
    fn a_slow_start_holds_nothing_up_and_can_be_stopped() {
        let exports = Exports { video: Some(SLOW), sound: Some(LOUD), ..Exports::NONE };
        loader::add(Plugin::new(Path::new("slow"), exports).unwrap());
        let slow = ["slow".to_owned()];
        let source = sleep_media_video::sources(&slow).0.remove(0);
        let listener = Listener::find(&slow).unwrap();
        let ((go, waits), (gone, stopped)) = (channel(), channel());
        (*GO.lock(), *STOPPED.lock()) = (Some(waits), Some(gone));

        let (peer, mut sent) = unbounded_channel();
        let (updates, mut told) = unbounded_channel();
        let mut voice = Voice {
            channel: ChannelId(1),
            session: None,
            peer,
            audio: None,
            tracks: HashMap::new(),
            share: None,
            watching: None,
            updates,
        };
        let (tx, started) = channel();
        let share = |voice: &mut Voice, number, listen| {
            let tx = tx.clone();
            voice.share(number, &source, Some((listener, listen)), (640, 360), 30, move |r| drop(tx.send(r))).unwrap();
        };

        // Stopped before the plugin was ready: nothing is sent, and it stops, too.
        share(&mut voice, 1, Listen::Apps(vec!["1".into()]));
        assert_eq!((voice.share_number(), voice.sharing()), (Some(1), false));
        assert_eq!(voice.share_plugins(), ["slow"; 2]);
        voice.stop_share();
        go.send(()).unwrap();
        assert_eq!(started.recv_timeout(WAIT).unwrap(), Ok(()));
        stopped.recv_timeout(WAIT).unwrap();
        assert_eq!((packets(&mut sent), voice.share_number()), ((0, 0), None));
        assert!(voice.share_plugins().is_empty());

        share(&mut voice, 2, Listen::Apps(vec!["1".into()]));
        go.send(()).unwrap();
        assert_eq!(started.recv_timeout(WAIT).unwrap(), Ok(()));
        voice.share_started();
        assert!(voice.sharing() && stopped.try_recv().is_err());
        // The sound starts after the picture; its thread is done with that once it stops.
        voice.share.as_mut().unwrap().wishes = channel().0;
        stopped.recv_timeout(WAIT).unwrap();
        assert_eq!(packets(&mut sent), (1, 5));
        voice.stop_share();

        // Without sound the picture goes on.
        share(&mut voice, 3, Listen::Everything);
        go.send(()).unwrap();
        assert_eq!(started.recv_timeout(WAIT).unwrap(), Ok(()));
        let notice = told.blocking_recv();
        assert!(matches!(notice, Some(Update::Notice(e)) if e.contains("нет доступа")));
        assert!(voice.share_number() == Some(3) && stopped.try_recv().is_err());
        assert_eq!(packets(&mut sent), (1, 0));
        voice.stop_share();
        stopped.recv_timeout(WAIT).unwrap();
    }
}
