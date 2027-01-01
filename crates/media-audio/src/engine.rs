use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use sleep_plugin::sound::Source;
use tracing::{debug, warn};

use crate::graph::{Graph, Track};
use crate::jitter::{JitterBuffer, Playout};
use crate::meter::{Meter, Meters};
use crate::pipeline::{Hold, Pipeline};
use crate::{AudioError, CHUNK, FRAME, ONLY_SPEECH, SAMPLE_RATE};

/// Everything happens once in this time.
const TICK: Duration = Duration::from_millis(10);
/// What is later than that is not made up for: the computer was asleep.
const LATE: Duration = Duration::from_millis(200);
/// Of an exit. Transparent for speech at 48 kHz mono.
pub const BITRATE: i32 = 48_000;
/// Probability from which on it is speech.
const SPEECH: f32 = 0.6;
/// Longest Opus packet: 120 ms.
const MAX_DECODED: usize = 5760;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Settings {
    /// What happens to all sound.
    pub graph: Graph,
    /// How loud the tracks of people are, by their notes. What is missing stays as it is.
    pub gains: HashMap<(i64, String), f32>,
    pub muted: bool,
    pub deafened: bool,
    /// Somebody looks at the nodes: [`AudioEvent::Meters`] are wanted.
    pub metered: bool,
    pub check: Option<Check>,
}

/// The user listens to themself. Nothing is sent in the meantime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Check {
    /// After the nodes on the way to the room. Otherwise after those of a received voice
    /// as well, as if somebody else spoke.
    pub as_other: bool,
    /// Otherwise it is only measured.
    pub hear: bool,
}

#[derive(Debug, Clone)]
pub enum AudioEvent {
    /// An Opus packet to send from the exit with this id; `time` is on the 48 kHz media clock.
    Packet { exit: Arc<str>, time: u64, data: Arc<[u8]> },
    /// `None` is the local user.
    Speaking { source: Option<i64>, speaking: bool },
    /// A node stopped working; the signal now passes it by.
    NodeError(String),
    /// Ten times a second for every [`Track`], if they are [wanted](Settings::metered).
    Meters(Meters),
}

enum Control {
    Settings(Settings),
    Play(u64, Box<Voice>),
    Packet { id: u64, time: u64, data: Arc<[u8]> },
    Gain(u64, f32),
    Silence(u64),
    Message { id: String, message: Box<dyn Any + Send> },
    Stop,
}

/// Handle to the audio thread. Dropping it ends all nodes, soon.
pub struct AudioEngine {
    control: mpsc::Sender<Control>,
}

impl AudioEngine {
    /// `on_event` runs on the audio thread and must not block.
    pub fn start(settings: Settings, on_event: impl FnMut(AudioEvent) + Send + 'static) -> Result<Self, AudioError> {
        let (control, inbox) = mpsc::channel();
        std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || Worker::new(settings, Box::new(on_event)).run(&inbox))
            .map_err(AudioError::Thread)?;
        Ok(Self { control })
    }

    /// Without a thread: nothing happens but in the calls of [`Manual`].
    pub fn manual(settings: Settings, on_event: impl FnMut(AudioEvent) + Send + 'static) -> (Self, Manual) {
        let (control, inbox) = mpsc::channel();
        (Self { control }, Manual { worker: Worker::new(settings, Box::new(on_event)), inbox })
    }

    pub fn apply(&self, settings: Settings) {
        let _ = self.control.send(Control::Settings(settings));
    }

    /// Plays something that this `person` sends. What has a `note` has a [gain](Settings::gains).
    pub fn player(&self, track: Track, person: i64, note: Option<String>) -> Result<Player, AudioError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let player = Player { id: NEXT.fetch_add(1, Ordering::Relaxed), control: self.control.clone() };
        let _ = self.control.send(Control::Play(player.id, Box::new(Voice::new(track, person, note)?)));
        Ok(player)
    }

    /// Hands something to a node on the user's side, by the id of its extension. Ignored
    /// while it is not wired up, or the user is muted.
    pub fn message(&self, id: String, message: Box<dyn Any + Send>) {
        let _ = self.control.send(Control::Message { id, message });
    }
}

/// Stands in for the audio thread, see [`AudioEngine::manual`].
pub struct Manual {
    worker: Worker,
    inbox: mpsc::Receiver<Control>,
}

impl Manual {
    /// The next 10 ms.
    pub fn tick(&mut self) {
        self.wait(Duration::ZERO);
        self.worker.tick();
    }

    /// Gives all nodes time to load.
    pub fn wait(&mut self, patience: Duration) {
        self.inbox.try_iter().for_each(|control| self.worker.control(control));
        self.worker.pipelines().for_each(|(_, p)| p.wait(patience));
    }
}

/// Plays one track of somebody, until it is dropped.
pub struct Player {
    id: u64,
    control: mpsc::Sender<Control>,
}

impl Player {
    /// Queues a received Opus packet.
    pub fn play(&self, time: u64, data: Arc<[u8]>) {
        let _ = self.control.send(Control::Packet { id: self.id, time, data });
    }

    /// Changes how loud it is, 1 at first. May be called from any thread.
    pub fn gain(&self) -> impl Fn(f32) + Send + 'static {
        let (id, control) = (self.id, self.control.clone());
        move |gain| drop(control.send(Control::Gain(id, gain)))
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.control.send(Control::Silence(self.id));
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        let _ = self.control.send(Control::Stop);
    }
}

/// What leaves through one exit: collects 10 ms blocks until they fill a packet.
struct Outgoing {
    exit: Arc<str>,
    only_speech: bool,
    encoder: Encoder,
    frame: Vec<f32>,
    /// One of the collected blocks is to be sent.
    active: bool,
}

impl Outgoing {
    /// Joins the others, which have `filled` samples of their packets already.
    fn new(exit: &str, filled: usize) -> Result<Self, AudioError> {
        let mut encoder = Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Voip)?;
        encoder.set_bitrate(Bitrate::Bits(BITRATE))?;
        encoder.set_signal(Signal::Voice)?;
        // In-band FEC lets the receiver rebuild a lost packet from the next.
        encoder.set_inband_fec(true)?;
        encoder.set_packet_loss_perc(5)?;
        let mut frame = Vec::with_capacity(FRAME);
        frame.resize(filled, 0.0);
        Ok(Self { exit: exit.into(), only_speech: true, encoder, frame, active: false })
    }

    /// Ends the packet. There is none if nothing in it was to be sent.
    fn packet(&mut self, muted: bool) -> Option<Arc<[u8]>> {
        let sending = std::mem::take(&mut self.active) && !muted;
        let data = sending.then(|| self.encoder.encode_vec_float(&self.frame, 1275));
        self.frame.clear();
        Some(data?.inspect_err(|e| warn!("opus encode: {e}")).ok()?.into())
    }
}

/// The nodes of the user, and Opus packets out.
struct Uplink {
    outgoing: Vec<Outgoing>,
    /// Samples that each of them has collected.
    filled: usize,
    pipeline: Pipeline,
    /// Open while the user speaks.
    speaking: Hold,
    time: u64,
    was_sending: bool,
}

impl Uplink {
    fn new() -> Self {
        Self {
            outgoing: vec![],
            filled: 0,
            pipeline: Pipeline::new(Track::Microphone, Source::Microphone),
            speaking: Hold::default(),
            time: 0,
            was_sending: false,
        }
    }

    /// Exits that stay are not interrupted.
    fn configure(&mut self, settings: &Settings) {
        match settings.check {
            Some(check) => self.pipeline.configure(&settings.graph.checked(check.as_other)),
            None => self.pipeline.configure(&settings.graph),
        }
        let mut old = std::mem::take(&mut self.outgoing);
        for exit in settings.graph.exits() {
            let known = old.iter().position(|o| *o.exit == *exit.id).map(|i| old.swap_remove(i));
            let new = || Outgoing::new(&exit.id, self.filled).inspect_err(|e| warn!("{e}")).ok();
            if let Some(mut outgoing) = known.or_else(new) {
                outgoing.only_speech = ONLY_SPEECH.repair(exit.values.get(ONLY_SPEECH.id).copied()) != 0.0;
                self.outgoing.push(outgoing);
            }
        }
    }

    /// The next 10 ms; every second call may emit packets.
    fn tick(&mut self, muted: bool, volume: f32, emit: &mut dyn FnMut(AudioEvent)) {
        self.pipeline.process(&[], volume, |e| emit(AudioEvent::NodeError(e)));
        let speaks = self.speaking.open(self.pipeline.speech >= SPEECH);
        for outgoing in &mut self.outgoing {
            let wired = self.pipeline.exit(&outgoing.exit);
            outgoing.active |= wired.is_some() && (speaks || !outgoing.only_speech);
            outgoing.frame.extend(wired.unwrap_or(&[0.0; CHUNK]));
        }
        self.filled = (self.filled + CHUNK) % FRAME;
        if self.filled > 0 {
            return;
        }
        let mut sending = false;
        for outgoing in &mut self.outgoing {
            if let Some(data) = outgoing.packet(muted) {
                sending = true;
                emit(AudioEvent::Packet { exit: outgoing.exit.clone(), time: self.time, data });
            }
        }
        if sending != std::mem::replace(&mut self.was_sending, sending) {
            emit(AudioEvent::Speaking { source: None, speaking: sending });
        }
        // The clock runs through silence, so receivers see pauses as pauses.
        self.time += FRAME as u64;
    }
}

/// Received packets in, 10 ms of sound out.
struct Playback {
    jitter: JitterBuffer,
    decoder: Decoder,
    /// Decoded, but not played yet: left and right.
    pcm: [Vec<f32>; 2],
    /// There is more than silence.
    active: bool,
}

impl Playback {
    fn next(&mut self) -> [[f32; CHUNK]; 2] {
        if self.pcm[0].len() < CHUNK {
            let mut buf = [0.0f32; MAX_DECODED * 2];
            let playout = self.jitter.pop();
            self.active = playout != Playout::Silence;
            let decoded = match playout {
                Playout::Packet(data) => self.decoder.decode_float(&data, &mut buf, false),
                Playout::Lost(Some(next)) => self.decoder.decode_float(&next, &mut buf[..FRAME * 2], true),
                // Empty input asks the decoder for packet loss concealment.
                Playout::Lost(None) => self.decoder.decode_float(&[], &mut buf[..FRAME * 2], false),
                Playout::Silence => Ok(FRAME),
            };
            let frames = decoded.unwrap_or_else(|e| {
                debug!("opus decode: {e}");
                FRAME
            });
            for (n, pcm) in self.pcm.iter_mut().enumerate() {
                pcm.extend(buf[..frames * 2].iter().skip(n).step_by(2));
            }
        }
        self.pcm.each_mut().map(|pcm| {
            let mut chunk = [0.0; CHUNK];
            chunk.iter_mut().zip(pcm.drain(..CHUNK)).for_each(|(c, s)| *c = s);
            chunk
        })
    }
}

/// Something that somebody sends.
struct Voice {
    person: i64,
    note: Option<String>,
    pipeline: Pipeline,
    playback: Playback,
    gain: f32,
    /// Blocks since it was last heard.
    idle: u32,
}

impl Voice {
    /// Silence that still goes through the nodes, for what they hold back: 500 ms.
    const TAIL: u32 = 50;

    fn new(track: Track, person: i64, note: Option<String>) -> Result<Self, AudioError> {
        let decoder = Decoder::new(SAMPLE_RATE, Channels::Stereo)?;
        let playback = Playback { jitter: JitterBuffer::default(), decoder, pcm: [vec![], vec![]], active: false };
        let pipeline = Pipeline::new(track, Source::Person(person));
        Ok(Self { person, note, pipeline, playback, gain: 1.0, idle: Self::TAIL })
    }

    /// The next 10 ms.
    fn tick(&mut self, settings: &Settings, volume: f32, failed: impl FnMut(String)) {
        let sides = self.playback.next();
        self.idle = if self.playback.active { 0 } else { self.idle.saturating_add(1) };
        // Nodes get ready in there, so not only once there is something to hear.
        if self.idle <= Self::TAIL || self.pipeline.is_loading() {
            let set = self.note.as_ref().and_then(|n| settings.gains.get(&(self.person, n.clone())));
            self.pipeline.process(&sides, volume * self.gain * set.unwrap_or(&1.0), failed);
        }
    }
}

struct Worker {
    settings: Settings,
    emit: Box<dyn FnMut(AudioEvent) + Send>,
    uplink: Uplink,
    /// By the ids of their players.
    voices: HashMap<u64, Voice>,
    /// People with a voice that is heard now.
    speaking: HashSet<i64>,
    /// While somebody looks at the nodes.
    meters: Option<[Meter; 3]>,
}

impl Worker {
    fn new(settings: Settings, emit: Box<dyn FnMut(AudioEvent) + Send>) -> Self {
        let mut new = Self {
            settings: Settings::default(),
            emit,
            uplink: Uplink::new(),
            voices: HashMap::new(),
            speaking: HashSet::new(),
            meters: None,
        };
        new.control(Control::Settings(settings));
        new
    }

    fn run(mut self, inbox: &mpsc::Receiver<Control>) {
        let mut due = Instant::now();
        loop {
            let now = Instant::now();
            if now >= due {
                self.tick();
                due = if now > due + LATE { now } else { due } + TICK;
                continue;
            }
            match inbox.recv_timeout(due - now) {
                Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(control) => self.control(control),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn control(&mut self, control: Control) {
        match control {
            Control::Settings(mut new) => {
                new.graph.check_wires();
                self.measure(&new);
                let old = std::mem::replace(&mut self.settings, new);
                let new = &self.settings;
                self.uplink.configure(new);
                self.voices.values_mut().for_each(|v| v.pipeline.configure(&new.graph));
                // Not with every change, or a sound would end when the user moves a slider.
                if new.muted && !old.muted {
                    self.uplink.pipeline.stop();
                }
            }
            Control::Play(id, mut voice) => {
                voice.pipeline.configure(&self.settings.graph);
                self.voices.insert(id, *voice);
            }
            Control::Packet { id, time, data } => {
                if let Some(voice) = self.voices.get_mut(&id) {
                    voice.playback.jitter.push(time, data);
                }
            }
            Control::Gain(id, gain) => {
                if let Some(voice) = self.voices.get_mut(&id) {
                    voice.gain = gain;
                }
            }
            Control::Silence(id) => drop(self.voices.remove(&id)),
            Control::Message { id, message } => {
                if !self.settings.muted {
                    self.uplink.pipeline.message(&id, message);
                }
            }
            Control::Stop => {}
        }
    }

    /// Of the user, and of everything that is played.
    fn pipelines(&mut self) -> impl Iterator<Item = (u64, &mut Pipeline)> {
        let voices = self.voices.iter_mut().map(|(id, v)| (*id, &mut v.pipeline));
        std::iter::once((0, &mut self.uplink.pipeline)).chain(voices)
    }

    /// Delays are kept until the node, or its settings, change.
    fn measure(&mut self, new: &Settings) {
        let old = &self.settings.graph;
        match &mut self.meters {
            Some(meters) if new.metered => {
                for slot in new.graph.nodes.iter().filter(|s| old.slot(&s.id) != Some(s)) {
                    meters.iter_mut().for_each(|m| m.forget(&slot.id));
                }
            }
            _ => self.meters = new.metered.then(|| Track::ALL.map(Meter::new)),
        }
    }

    /// The next 10 ms of everything.
    fn tick(&mut self) {
        // Who checks themself hears that even if they hear nobody else. Muting is decided here,
        // where no node can get around it.
        let Settings { muted, deafened, check, .. } = self.settings;
        let hears = f32::from(!deafened);
        self.uplink.tick(muted || check.is_some(), check.map_or(hears, |c| f32::from(c.hear)), &mut self.emit);
        for voice in self.voices.values_mut() {
            voice.tick(&self.settings, hears, |e| (self.emit)(AudioEvent::NodeError(e)));
        }
        // Whoever has several exits speaks as long as one of them is heard.
        let active = self.voices.values().filter(|v| v.playback.active && v.pipeline.track == Track::People);
        let speaking: HashSet<_> = active.map(|v| v.person).collect();
        for person in speaking.symmetric_difference(&self.speaking) {
            (self.emit)(AudioEvent::Speaking { source: Some(*person), speaking: speaking.contains(person) });
        }
        self.speaking = speaking;
        if let Some(mut meters) = self.meters.take() {
            for meter in &mut meters {
                let track = meter.track;
                let meters = meter.tick(self.pipelines().filter(|(_, p)| p.track == track));
                meters.into_iter().for_each(|m| (self.emit)(AudioEvent::Meters(m)));
            }
            self.meters = Some(meters);
        }
    }
}
