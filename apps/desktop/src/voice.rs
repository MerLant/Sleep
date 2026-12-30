//! One stay in a voice channel: the WebRTC peer, audio devices, the outgoing
//! screen share and the incoming one.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;
use sleep_media_audio::{AudioEngine, AudioEvent, Nodes, ScreenEncoder};
use sleep_media_core::{EncodedFrame, Peer, PeerCommand, PeerEvent};
use sleep_media_video::{Listen, Listener, Listening, Share, ShareEvent, Sounds, Stream, Viewer};
use sleep_plugin_kit::sharing::least_bitrate;
use sleep_protocol::{ChannelId, TrackInfo, TrackKind, UserId};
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

/// Our screen. The plugin works on a thread of its own, which stops it once this is
/// dropped: a system may take long to start or stop a capture.
struct Sharing {
    number: u64,
    plugin: &'static str,
    /// Bits per second that are left for the sound.
    sound: u32,
    /// What is heard with it. On another thread, as captures start slowly, too.
    sounds: Sender<Sounds>,
    wishes: Sender<Wish>,
    started: bool,
    /// Cleared when it is stopped. What the plugin still sends is dropped then.
    live: Arc<Mutex<bool>>,
}

enum Wish {
    /// What our connection takes.
    Bitrate(u32),
    /// What the slowest viewer takes.
    Viewers(u32),
    Keyframe,
    /// Something else, or in another quality.
    Switch(Box<Stream>),
    /// The capture that was started last has taken over, or has failed before.
    TookOver,
    Lost(String),
    Stop,
}

impl Drop for Sharing {
    fn drop(&mut self) {
        let _ = self.wishes.send(Wish::Stop);
    }
}

/// Which capture the others see. While another one starts, the old one goes on.
struct Turn {
    /// Captures are counted from 1.
    current: u64,
    /// Takes over with its first packet.
    next: Option<u64>,
    start: Instant,
    /// Every capture has a clock of its own; the stream has one.
    offset: u64,
    last: u64,
}

impl Turn {
    fn new() -> Self {
        Self { current: 1, next: None, start: Instant::now(), offset: 0, last: 0 }
    }

    fn take_over(&mut self, capture: u64, time: u64) {
        (self.current, self.next) = (capture, None);
        let now = self.start.elapsed().as_micros() as u64 * 9 / 100;
        self.offset = now.max(self.last + 1).saturating_sub(time);
    }

    /// Time of a packet of the current capture in the stream.
    fn time(&mut self, time: u64) -> u64 {
        self.last = time + self.offset;
        self.last
    }
}

/// What all captures of a share have in common.
#[derive(Clone)]
struct Line {
    peer: UnboundedSender<PeerCommand>,
    updates: UnboundedSender<Update>,
    wishes: Sender<Wish>,
    live: Arc<Mutex<bool>>,
    turn: Arc<Mutex<Turn>>,
    sound_bitrate: u32,
    /// Slow viewers do not bring the bitrate below that.
    least: Arc<AtomicU32>,
}

/// What a share may use: all that our connection takes, unless a viewer takes less.
fn share_bitrate(ours: u32, viewers: u32, least: u32) -> u32 {
    ours.min(viewers.max(least))
}

impl Line {
    fn start(&self, capture: u64, stream: &Stream, bitrate: u32) -> Result<Share, String> {
        let (line, fps, adaptive) = (self.clone(), stream.request.fps, stream.request.adaptive);
        // Until it has taken over.
        let mut format = None;
        let mut replacement = (capture != 1).then(|| (stream.plugin(), stream.request.clone()));
        let on_event = move |event| {
            // Held while sending, so that nothing comes after `stop_share`.
            let live = line.live.lock();
            let mut turn = line.turn.lock();
            if !*live || (turn.current != capture && turn.next != Some(capture)) {
                return;
            }
            let waits = turn.current != capture;
            match event {
                ShareEvent::Format { width, height, bitrate } => {
                    info!("sharing {width}x{height}@{fps}, up to {} kbit/s", bitrate / 1000);
                    let command = PeerCommand::DesiredScreenBitrate((bitrate + line.sound_bitrate).into());
                    let least = if adaptive { least_bitrate(width, height, fps).min(bitrate) } else { bitrate };
                    if waits {
                        format = Some((command, least));
                    } else {
                        line.least.store(least, Ordering::Relaxed);
                        let _ = line.peer.send(command);
                    }
                }
                ShareEvent::Packet { time, data, .. } => {
                    if waits {
                        turn.take_over(capture, time);
                        if let Some((command, least)) = format.take() {
                            line.least.store(least, Ordering::Relaxed);
                            let _ = line.peer.send(command);
                        }
                        // Keep the old selection until the first frame of the replacement.
                        let _ = line.updates.send(Update::Sharing(replacement.take()));
                        let _ = line.wishes.send(Wish::TookOver);
                    }
                    let _ = line.peer.send(PeerCommand::Video(EncodedFrame { time: turn.time(time), data }));
                }
                ShareEvent::Ended(reason) if waits => {
                    turn.next = None;
                    let _ = line.wishes.send(Wish::Lost(reason));
                }
                ShareEvent::Ended(reason) => {
                    warn!("sharing ended: {reason}");
                    let _ = line.updates.send(Update::ShareEnded(reason));
                }
            }
        };
        Share::start(stream, bitrate, on_event)
    }

    /// Runs the captures until the share is over.
    fn run(&self, first: Share, inbox: Receiver<Wish>) {
        let (mut current, mut next) = (first, None::<(u64, Share)>);
        let (mut started, mut ours, mut viewers) = (1, FIRST_VIDEO_BITRATE, u32::MAX);
        let failed = |e: String| {
            warn!("the share is not switched: {e}");
            let _ = self.updates.send(Update::Notice(format!("Показ не переключён, идёт прежний: {e}")));
        };
        for wish in inbox {
            match wish {
                Wish::Bitrate(_) | Wish::Viewers(_) => {
                    match wish {
                        Wish::Bitrate(to) => ours = to,
                        Wish::Viewers(to) => viewers = to,
                        _ => {}
                    }
                    let to = share_bitrate(ours, viewers, self.least.load(Ordering::Relaxed));
                    current.set_bitrate(to);
                    next.iter_mut().for_each(|(_, share)| share.set_bitrate(to));
                }
                Wish::Keyframe => current.request_keyframe(),
                Wish::Switch(stream) => {
                    started += 1;
                    // Whatever has not taken over by now never will.
                    let now = {
                        let mut turn = self.turn.lock();
                        turn.next = Some(started);
                        turn.current
                    };
                    // Without the lock: dropping waits for the plugin, which may be about to send.
                    if let Some((_, share)) = next.take_if(|(capture, _)| *capture == now) {
                        current = share;
                    }
                    drop(next.take());
                    let bitrate = share_bitrate(ours, viewers, self.least.load(Ordering::Relaxed));
                    match self.start(started, &stream, bitrate) {
                        Ok(share) => next = Some((started, share)),
                        Err(e) => {
                            self.turn.lock().next = None;
                            failed(e);
                        }
                    }
                }
                Wish::TookOver => {
                    let now = self.turn.lock().current;
                    if let Some((_, share)) = next.take_if(|(capture, _)| *capture == now) {
                        current = share;
                    }
                }
                Wish::Lost(reason) => {
                    // Unless another one has been started since.
                    if self.turn.lock().next.is_none() {
                        next = None;
                    }
                    failed(reason);
                }
                Wish::Stop => return,
            }
        }
    }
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
            share: None,
            watching: None,
            updates,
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

    /// Returns at once; `on_started` is called when the plugin has started, or has
    /// failed to. `number` tells this share from others. The sound comes later; if
    /// it fails, the user is told, and the picture goes on.
    pub fn share(
        &mut self,
        number: u64,
        stream: Stream,
        on_started: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> Result<()> {
        self.stop_share();
        let (peer, updates) = (self.peer.clone(), self.updates.clone());
        let listener = stream.listener();
        let live = Arc::new(Mutex::new(true));
        let (wishes, inbox) = channel();
        // Also if it is silent at first.
        let sound_bitrate = if listener.is_some() { ScreenEncoder::BITRATE } else { 0 };
        let (sounds, wanted) = channel();
        let _ = sounds.send(stream.sounds.clone());
        let sharing = Sharing {
            number,
            plugin: stream.plugin(),
            sound: sound_bitrate,
            sounds,
            wishes: wishes.clone(),
            started: false,
            live: live.clone(),
        };
        let start_sound = {
            let (peer, updates, live) = (peer.clone(), updates.clone(), live.clone());
            move || {
                let hear = move || hear(listener?, &wanted, peer, updates, live);
                std::thread::Builder::new().name("share-sound".into()).spawn(hear)
            }
        };
        let line = Line {
            peer,
            updates,
            wishes,
            live,
            turn: Arc::new(Mutex::new(Turn::new())),
            sound_bitrate,
            least: Arc::default(),
        };
        std::thread::Builder::new().name("video-share".into()).spawn(move || {
            let share = match line.start(1, &stream, FIRST_VIDEO_BITRATE) {
                Ok(share) => share,
                Err(e) => return on_started(Err(e)),
            };
            on_started(Ok(()));
            if let Err(e) = start_sound() {
                warn!("no thread for the sound: {e}");
            }
            line.run(share, inbox);
        })?;
        self.share = Some(sharing);
        Ok(())
    }

    /// Shows something else, or in another quality, without a pause: until that has
    /// started, and if it fails, the others see what they have seen. `false` if nothing
    /// is shown, or by another plugin.
    pub fn switch_share(&self, stream: &Stream) -> bool {
        let Some(share) = self.share.as_ref().filter(|s| s.plugin == stream.plugin()) else { return false };
        let _ = share.sounds.send(stream.sounds.clone());
        share.wishes.send(Wish::Switch(Box::new(stream.clone()))).is_ok()
    }

    /// Something else is heard with our screen now, or as loud.
    pub fn set_sounds(&self, sounds: Sounds) {
        if let Some(share) = &self.share {
            let _ = share.sounds.send(sounds);
        }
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

    /// The plugin that shows our screen, or is about to.
    pub fn share_plugin(&self) -> Option<&'static str> {
        self.share.as_ref().map(|s| s.plugin)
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

    /// The server repeats it every second.
    pub fn viewer_limit(&mut self, bps: u64) {
        if let Some(s) = &self.share {
            let _ = s.wishes.send(Wish::Viewers(bps.min(u64::from(u32::MAX)) as u32));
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

/// Sends what is `wanted`, until nobody can want anything any more. The user is told
/// if that does not work.
fn hear(
    listener: Listener,
    wanted: &Receiver<Sounds>,
    peer: UnboundedSender<PeerCommand>,
    updates: UnboundedSender<Update>,
    live: Arc<Mutex<bool>>,
) -> Option<()> {
    let failed = {
        let live = live.clone();
        move |what: &str, e: String| {
            warn!("sound of the screen, {what}: {e}");
            if *live.lock() {
                let _ = updates.send(Update::Notice(format!("Звук показа не передаётся ({what}): {e}")));
            }
        }
    };
    let mut encoder = ScreenEncoder::new().map_err(|e| failed("Opus", e.to_string())).ok()?;
    let on_samples = move |samples: &[f32]| {
        // Held while sending, so that nothing comes after `stop_share`.
        let live = live.lock();
        if *live {
            encoder.push(samples, Instant::now(), |time, data| {
                let _ = peer.send(PeerCommand::ScreenSound(EncodedFrame { time, data }));
            });
        }
    };
    let mut listening: Listening = listener.open(on_samples, move |sound, e| match sound {
        Listen::Everything => failed("весь компьютер", e),
        Listen::App(name) => failed(name, e),
    });
    while let Ok(sounds) = wanted.recv() {
        // Only the last one counts, if the user was faster.
        listening.set(&wanted.try_iter().last().unwrap_or(sounds));
    }
    Some(())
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
    use sleep_plugin::loader::Plugin;
    use sleep_plugin::sound::{self, Sound};
    use sleep_plugin::video::{self, Request, Sink, Video};
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    #[test]
    fn slow_viewers_get_less_but_not_too_little() {
        assert_eq!(least_bitrate(1920, 1080, 60), 1_866_240);
        assert_eq!(share_bitrate(7_000, u32::MAX, 2_000), 7_000);
        assert_eq!(share_bitrate(7_000, 3_000, 2_000), 3_000);
        assert_eq!(share_bitrate(7_000, 1_000, 2_000), 2_000);
        // Nothing gets more than our own connection takes.
        assert_eq!(share_bitrate(1_500, 1_000, 2_000), 1_500);
    }

    /// Starts when the test lets it, like a system that asks for permission.
    const SLOW: Video = Video { share: Some(start), watch: None };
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

    fn start(_: Request, _: u32, sink: Sink) -> Result<Box<dyn video::Share>, String> {
        GO.lock().as_ref().unwrap().recv_timeout(WAIT).map_err(|e| e.to_string())?;
        sink.format(640, 360, 1_000_000);
        sink.packet(0, true, &[1]);
        Ok(Box::new(Running))
    }

    /// Plays a tenth of a second at once, or has no permission.
    const LOUD: Sound = Sound {
        apps: || Ok(vec![]),
        within: |_| vec![],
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
        let slow = Plugin::new(Path::new("slow"), exports).unwrap();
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
            let (source, options) = ("screen".into(), Default::default());
            let request = Request { source, max_width: 640, max_height: 360, fps: 30, adaptive: true, options };
            let stream = Stream::new(slow, request, Sounds::from([(listen, 100)])).unwrap();
            voice.share(number, stream, move |r| drop(tx.send(r))).unwrap();
        };

        // Stopped before the plugin was ready: nothing is sent, and it stops, too.
        share(&mut voice, 1, Listen::App("1".into()));
        assert_eq!((voice.share_number(), voice.sharing()), (Some(1), false));
        assert_eq!(voice.share_plugin(), Some("slow"));
        voice.stop_share();
        go.send(()).unwrap();
        assert_eq!(started.recv_timeout(WAIT).unwrap(), Ok(()));
        stopped.recv_timeout(WAIT).unwrap();
        assert_eq!((packets(&mut sent), voice.share_number()), ((0, 0), None));
        assert!(voice.share_plugin().is_none());

        share(&mut voice, 2, Listen::App("1".into()));
        go.send(()).unwrap();
        assert_eq!(started.recv_timeout(WAIT).unwrap(), Ok(()));
        voice.share_started();
        assert!(voice.sharing() && stopped.try_recv().is_err());
        // The sound starts after the picture, and another program at any time.
        let mut wait_for = |wanted| {
            let (start, mut all) = (Instant::now(), (0, 0));
            while all != wanted {
                assert!(start.elapsed() < WAIT, "{all:?} instead of {wanted:?}");
                std::thread::sleep(Duration::from_millis(5));
                let new = packets(&mut sent);
                all = (all.0 + new.0, all.1 + new.1);
            }
        };
        wait_for((1, 5));
        voice.set_sounds(Sounds::from([(Listen::App("2".into()), 100)]));
        wait_for((0, 5));
        voice.stop_share();
        stopped.recv_timeout(WAIT).unwrap();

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

    static SINKS: Mutex<Vec<(String, Sink)>> = Mutex::new(vec![]);
    static GONE: Mutex<Vec<String>> = Mutex::new(vec![]);

    struct Named(String);
    impl video::Share for Named {
        fn set_bitrate(&mut self, _: u32) {}
        fn request_keyframe(&mut self) {}
    }
    impl Drop for Named {
        fn drop(&mut self) {
            GONE.lock().push(self.0.clone());
        }
    }

    /// Sends what the test sends for it.
    fn start_named(request: Request, _: u32, sink: Sink) -> Result<Box<dyn video::Share>, String> {
        if request.source == "closed" {
            return Err("окно закрыто".into());
        }
        SINKS.lock().push((request.source.clone(), sink));
        Ok(Box::new(Named(request.source)))
    }

    #[test]
    fn another_capture_takes_over_without_a_pause() {
        const NAMED: Video = Video { share: Some(start_named), watch: None };
        let exports = Exports { video: Some(NAMED), ..Exports::NONE };
        let plugin = Plugin::new(Path::new("named"), exports).unwrap();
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
        let stream = |source: &str| {
            let (source, options) = (source.into(), Default::default());
            let request = Request { source, max_width: 640, max_height: 360, fps: 30, adaptive: true, options };
            Stream::new(plugin, request, Sounds::new()).unwrap()
        };
        let until = |done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() {
                assert!(start.elapsed() < WAIT, "it takes too long");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let sink = |name: &str| {
            until(&|| SINKS.lock().iter().any(|(n, _)| n == name));
            SINKS.lock().iter().find(|(n, _)| n == name).unwrap().1.clone()
        };
        let mut packets = || -> Vec<(u8, u64)> {
            let sent = std::iter::from_fn(|| sent.try_recv().ok());
            sent.filter_map(|c| if let PeerCommand::Video(f) = c { Some((f.data[0], f.time)) } else { None }).collect()
        };

        assert!(!voice.switch_share(&stream("a")));
        voice.share(1, stream("a"), |_| {}).unwrap();
        let a = sink("a");
        a.packet(900_000, true, &[1]);

        // It has started, but has no picture yet.
        assert!(voice.switch_share(&stream("b")));
        let b = sink("b");
        a.packet(900_001, false, &[2]);
        assert!(told.try_recv().is_err());
        b.packet(0, true, &[3]);
        assert!(
            matches!(told.blocking_recv(), Some(Update::Sharing(Some(("named", request)))) if request.source == "b")
        );
        a.packet(900_002, false, &[4]);
        b.packet(10, false, &[5]);
        let got = packets();
        assert_eq!(got.iter().map(|(data, _)| *data).collect::<Vec<_>>(), [1, 2, 3, 5]);
        assert!(got.windows(2).all(|w| w[0].1 < w[1].1) && got[3].1 - got[2].1 == 10, "{got:?}");
        until(&|| *GONE.lock() == ["a"]);

        // One fails at once, one later: the old one goes on.
        voice.switch_share(&stream("closed"));
        voice.switch_share(&stream("broken"));
        sink("broken").ended("нет кодировщика");
        for reason in ["окно закрыто", "нет кодировщика"] {
            assert!(matches!(told.blocking_recv(), Some(Update::Notice(e)) if e.contains(reason)));
        }
        until(&|| *GONE.lock() == ["a", "broken"]);
        b.packet(20, false, &[6]);
        assert_eq!(packets().len(), 1);
        // Then it ends for real.
        b.ended("источник закрыт");
        assert!(matches!(told.blocking_recv(), Some(Update::ShareEnded(_))));
        voice.stop_share();
        until(&|| *GONE.lock() == ["a", "broken", "b"]);
        assert!(packets().is_empty());
    }
}
