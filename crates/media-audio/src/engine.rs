use std::any::Any;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use sleep_dsp::soft_clip;
use sleep_plugin::sound::Source;
use tracing::{debug, error, warn};

use crate::delay::Delays;
use crate::device::{Input, Output, open_input, open_output};
use crate::dsp::{EchoCanceller, Resampler};
use crate::graph::{self, Graph, Track};
use crate::jitter::{JitterBuffer, Playout};
use crate::meter::{Meter, Meters};
use crate::pipeline::{Health, Hold, Monitor, Pipeline, audible, peak};
use crate::{AudioError, CHUNK, FRAME, SAMPLE_RATE};

const TICK: Duration = Duration::from_millis(5);
const REOPEN_AFTER: Duration = Duration::from_secs(1);
/// Transparent for speech at 48 kHz mono.
const VOICE_BITRATE: i32 = 48_000;
/// Mono as well, but music.
const SOUNDS_BITRATE: i32 = 64_000;
/// Probability from which on it is speech.
const SPEECH: f32 = 0.6;
/// Longest Opus packet: 120 ms.
const MAX_DECODED: usize = 5760;

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub input: Option<String>,
    pub output: Option<String>,
    /// What happens to all sound but that of streams.
    pub graph: Graph,
    /// The voice is sent while the user speaks. Otherwise always.
    pub only_speech: bool,
    /// How loud everyone is. Who is missing stays as they are.
    pub gains: HashMap<i64, Gains>,
    /// The same for what the user hears of their own nodes.
    pub monitor_gain: f32,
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

impl Default for Settings {
    fn default() -> Self {
        Self {
            input: None,
            output: None,
            graph: Graph::default(),
            only_speech: true,
            gains: HashMap::new(),
            monitor_gain: 1.0,
            muted: false,
            deafened: false,
            metered: false,
            check: None,
        }
    }
}

/// Factors for the two things a remote participant sends; 1 changes nothing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gains {
    pub voice: f32,
    pub sounds: f32,
}

impl Default for Gains {
    fn default() -> Self {
        Self { voice: 1.0, sounds: 1.0 }
    }
}

#[derive(Debug, Clone)]
pub enum AudioEvent {
    /// An Opus packet of the voice to send; `time` is on the 48 kHz media clock.
    Packet { time: u64, data: Arc<[u8]> },
    /// What goes beside the voice, on the same clock.
    Sounds { time: u64, data: Arc<[u8]> },
    /// `None` is the local user.
    Speaking { source: Option<i64>, speaking: bool },
    /// The device could not be opened; the engine keeps retrying.
    DeviceError(String),
    /// A node stopped working; the signal now passes it by.
    NodeError(String),
    /// Ten times a second for the user and for the others, if they are [wanted](Settings::metered).
    Meters(Meters),
}

enum Control {
    Settings(Settings),
    Packet { source: i64, time: u64, data: Arc<[u8]> },
    Sounds { source: i64, time: u64, data: Arc<[u8]> },
    Remove(i64),
    Stream { id: u64, time: u64, data: Arc<[u8]> },
    StreamGain(u64, f32),
    StreamStop(u64),
    Message { id: String, message: Box<dyn Any + Send> },
    Stop,
}

/// Handle to the audio thread. Dropping it stops the devices.
pub struct AudioEngine {
    control: mpsc::Sender<Control>,
    thread: Option<JoinHandle<()>>,
}

impl AudioEngine {
    /// `on_event` runs on the audio thread and must not block.
    pub fn start(
        mut settings: Settings,
        on_event: impl FnMut(AudioEvent) + Send + 'static,
    ) -> Result<Self, AudioError> {
        settings.graph.check_wires();
        let uplink = Uplink::new(&settings)?;
        let (control, inbox) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || Worker::new(settings, uplink, Box::new(on_event)).run(&inbox))
            .map_err(|_| AudioError::NoDevice("audio thread"))?;
        Ok(Self { control, thread: Some(thread) })
    }

    pub fn apply(&self, settings: Settings) {
        let _ = self.control.send(Control::Settings(settings));
    }

    /// Queues a received Opus packet of a remote speaker.
    pub fn play(&self, source: i64, time: u64, data: Arc<[u8]>) {
        let _ = self.control.send(Control::Packet { source, time, data });
    }

    /// Queues a received Opus packet of what somebody plays beside their voice.
    pub fn play_sounds(&self, source: i64, time: u64, data: Arc<[u8]>) {
        let _ = self.control.send(Control::Sounds { source, time, data });
    }

    /// For the sound of one more stream.
    pub fn stream(&self) -> StreamPlayer {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        StreamPlayer { id: NEXT.fetch_add(1, Ordering::Relaxed), control: self.control.clone() }
    }

    pub fn nodes(&self) -> Nodes {
        Nodes(self.control.clone())
    }

    pub fn remove(&self, source: i64) {
        let _ = self.control.send(Control::Remove(source));
    }
}

/// Reaches the nodes of the engine it came from; cheap to clone.
#[derive(Clone)]
pub struct Nodes(mpsc::Sender<Control>);

impl Nodes {
    /// Hands something to a node on the user's side, by the id of its extension. Ignored
    /// while it is not wired up, or the user is muted.
    pub fn message(&self, id: String, message: Box<dyn Any + Send>) {
        let _ = self.0.send(Control::Message { id, message });
    }
}

/// Plays the sound of somebody's stream, until it is dropped.
pub struct StreamPlayer {
    id: u64,
    control: mpsc::Sender<Control>,
}

impl StreamPlayer {
    /// Queues a received Opus packet.
    pub fn play(&self, time: u64, data: Arc<[u8]>) {
        let _ = self.control.send(Control::Stream { id: self.id, time, data });
    }

    /// Changes how loud it is, 1 at first. May be called from any thread.
    pub fn gain(&self) -> impl Fn(f32) + Send + 'static {
        let (id, control) = (self.id, self.control.clone());
        move |gain| drop(control.send(Control::StreamGain(id, gain)))
    }
}

impl Drop for StreamPlayer {
    fn drop(&mut self) {
        let _ = self.control.send(Control::StreamStop(self.id));
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        let _ = self.control.send(Control::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// One of the tracks we send: collects 10 ms blocks until they fill a packet.
struct Outgoing {
    encoder: Encoder,
    frame: Vec<f32>,
    /// One of the collected blocks is to be sent.
    active: bool,
}

impl Outgoing {
    fn new(mode: Application, signal: Signal, bitrate: i32) -> Result<Self, AudioError> {
        let mut encoder = Encoder::new(SAMPLE_RATE, Channels::Mono, mode)?;
        encoder.set_bitrate(Bitrate::Bits(bitrate))?;
        encoder.set_signal(signal)?;
        // In-band FEC lets the receiver rebuild a lost packet from the next.
        encoder.set_inband_fec(true)?;
        encoder.set_packet_loss_perc(5)?;
        Ok(Self { encoder, frame: Vec::with_capacity(FRAME), active: false })
    }

    fn push(&mut self, samples: &[f32; CHUNK], active: bool) {
        self.frame.extend_from_slice(samples);
        self.active |= active;
    }

    /// Ends the packet. There is none if nothing in it was to be sent.
    fn packet(&mut self, muted: bool) -> Option<Arc<[u8]>> {
        let sending = std::mem::take(&mut self.active) && !muted;
        let data = sending.then(|| self.encoder.encode_vec_float(&self.frame, 1275));
        self.frame.clear();
        Some(data?.inspect_err(|e| warn!("opus encode: {e}")).ok()?.into())
    }
}

/// Microphone samples in, Opus packets out.
struct Uplink {
    voice: Outgoing,
    /// What nodes put beside the voice.
    sounds: Outgoing,
    pipeline: Pipeline,
    /// Open while somebody speaks, and while a node plays something.
    holds: [Hold; 2],
    /// What the user hears of their own nodes.
    monitor: Monitor,
    monitored: Hold,
    check: Option<Check>,
    /// The nodes of a received voice, for the check.
    echo: Option<Pipeline>,
    /// The voice of the user, for the check.
    own: Monitor,
    meter: Meter,
    /// Of the last block: how likely it was speech, and how loud the voice was before and
    /// after `echo`.
    speech: f32,
    echoed: [f32; 2],
    muted: bool,
    time: u64,
    was_sending: bool,
}

impl Uplink {
    fn new(settings: &Settings) -> Result<Self, AudioError> {
        let mut new = Self {
            voice: Outgoing::new(Application::Voip, Signal::Voice, VOICE_BITRATE)?,
            sounds: Outgoing::new(Application::Audio, Signal::Music, SOUNDS_BITRATE)?,
            pipeline: Pipeline::new(Track::Microphone, Source::Microphone, &settings.graph, settings.only_speech),
            holds: Default::default(),
            monitor: Monitor::default(),
            monitored: Hold::default(),
            check: None,
            echo: None,
            own: Monitor::default(),
            meter: Meter::new(Track::Microphone),
            speech: 0.0,
            echoed: [0.0; 2],
            muted: false,
            time: 0,
            was_sending: false,
        };
        new.configure(settings);
        Ok(new)
    }

    fn configure(&mut self, settings: &Settings) {
        self.pipeline.detect = settings.only_speech;
        self.pipeline.probing = settings.metered;
        if settings.check != self.check {
            self.check = settings.check;
            self.own = Monitor::default();
        }
        if self.check.is_some_and(|c| c.as_other) {
            let new = || Pipeline::new(Track::Voices, Source::Microphone, &settings.graph, false);
            self.echo.get_or_insert_with(new).probing = settings.metered;
        } else {
            self.echo = None;
        }
        // Not with every change, or a sound would end when the user moves a slider.
        if settings.muted && !self.muted {
            self.pipeline.stop();
            self.monitor = Monitor::default();
        }
        self.muted = settings.muted;
    }

    /// Processes one 10 ms chunk; every second call may emit packets.
    fn push(&mut self, chunk: &[f32; CHUNK], emit: &mut dyn FnMut(AudioEvent)) {
        let out = self.pipeline.process(chunk, |e| emit(AudioEvent::NodeError(e)));
        self.speech = out.speech;
        let monitored = self.monitored.open(audible(&out.speakers));
        self.monitor.push(monitored.then_some(&out.speakers));
        let (voice, sounds) = (&out.voice, &out.sounds);
        let [speaking, sounding] = &mut self.holds;
        let speaks = speaking.open(out.speech >= SPEECH) || !self.pipeline.detect;
        let speaks = speaks && self.pipeline.has_voice();
        let sounding = sounding.open(audible(sounds));
        self.listen(if speaks { *voice } else { [0.0; CHUNK] }, emit);
        if self.pipeline.probing {
            let voice = if speaks { peak(voice) } else { 0.0 };
            let levels = [
                (graph::MICROPHONE, peak(chunk)),
                (graph::VOICE, voice),
                (graph::SOUNDS, peak(sounds)),
                (graph::SPEAKERS, peak(&out.speakers)),
            ];
            levels.into_iter().for_each(|(at, peak)| self.meter.level(at, peak));
        }
        self.voice.push(voice, speaks);
        // Several sounds at once may be too loud together.
        self.sounds.push(&sounds.map(soft_clip), sounding);
        if self.voice.frame.len() < FRAME {
            return;
        }
        // Muting is decided here, where no node can get around it.
        let muted = self.muted || self.check.is_some();
        let (voice, sounds) = (self.voice.packet(muted), self.sounds.packet(muted));
        let sending = voice.is_some() || sounds.is_some();
        if sending != self.was_sending {
            self.was_sending = sending;
            emit(AudioEvent::Speaking { source: None, speaking: sending });
        }
        if let Some(data) = voice {
            emit(AudioEvent::Packet { time: self.time, data });
        }
        if let Some(data) = sounds {
            emit(AudioEvent::Sounds { time: self.time, data });
        }
        // The clock runs through silence, so receivers see pauses as pauses.
        self.time += FRAME as u64;
    }

    /// Lets the user hear what would be sent.
    fn listen(&mut self, mut voice: [f32; CHUNK], emit: &mut dyn FnMut(AudioEvent)) {
        let Some(check) = self.check else { return };
        if let Some(echo) = &mut self.echo {
            let before = peak(&voice);
            voice = echo.process(&voice, |e| emit(AudioEvent::NodeError(e))).speakers;
            self.echoed = [before, peak(&voice)];
        }
        self.own.push(check.hear.then_some(&voice));
    }
}

/// Follows a volume control. A new volume is reached within a block, as a jump
/// would click.
#[derive(Default)]
struct Fader(Option<f32>);

impl Fader {
    /// The factor for every sample of the next block.
    fn next(&mut self, gain: f32) -> impl Fn(usize) -> f32 + use<> {
        let from = self.0.replace(gain).unwrap_or(gain);
        move |i| from + (gain - from) * ((i + 1) as f32 / CHUNK as f32)
    }

    fn add(&mut self, mix: &mut [f32; CHUNK], samples: &[f32; CHUNK], gain: f32) {
        let factor = self.next(gain);
        mix.iter_mut().zip(samples).enumerate().for_each(|(i, (m, s))| *m += s * factor(i));
    }
}

/// Received packets of one track with `N` channels in, sound out.
struct Playback<const N: usize> {
    jitter: JitterBuffer,
    decoder: Decoder,
    /// Decoded, but not played yet, channel by channel.
    pcm: [Vec<f32>; N],
    /// There is more than silence.
    active: bool,
}

impl<const N: usize> Playback<N> {
    fn new() -> Result<Self, AudioError> {
        let channels = if N == 1 { Channels::Mono } else { Channels::Stereo };
        Ok(Self {
            jitter: JitterBuffer::default(),
            decoder: Decoder::new(SAMPLE_RATE, channels)?,
            pcm: [const { vec![] }; N],
            active: false,
        })
    }

    /// The next 10 ms.
    fn next(&mut self) -> [[f32; CHUNK]; N] {
        if self.pcm[0].len() < CHUNK {
            let mut buf = [0.0f32; MAX_DECODED * 2];
            let playout = self.jitter.pop();
            self.active = playout != Playout::Silence;
            let decoded = match playout {
                Playout::Packet(data) => self.decoder.decode_float(&data, &mut buf[..MAX_DECODED * N], false),
                Playout::Lost(Some(next)) => self.decoder.decode_float(&next, &mut buf[..FRAME * N], true),
                // Empty input asks the decoder for packet loss concealment.
                Playout::Lost(None) => self.decoder.decode_float(&[], &mut buf[..FRAME * N], false),
                Playout::Silence => Ok(FRAME),
            };
            let frames = decoded.unwrap_or_else(|e| {
                debug!("opus decode: {e}");
                FRAME
            });
            for (n, pcm) in self.pcm.iter_mut().enumerate() {
                pcm.extend(buf[..frames * N].iter().skip(n).step_by(N));
            }
        }
        self.pcm.each_mut().map(|pcm| {
            let mut chunk = [0.0; CHUNK];
            chunk.iter_mut().zip(pcm.drain(..CHUNK)).for_each(|(c, s)| *c = s);
            chunk
        })
    }
}

/// One of the two things a remote participant sends, and the nodes it goes through.
struct Part {
    playback: Playback<1>,
    fader: Fader,
    pipeline: Pipeline,
    /// Blocks since it was last heard.
    idle: u32,
    /// How loud the last block was before and after the nodes, and whether it was speech.
    heard: [f32; 2],
    likely: f32,
}

impl Part {
    /// Silence that still goes through the nodes, for what they hold back: 500 ms.
    const TAIL: u32 = 50;

    fn new(track: Track, source: Source, graph: &Graph, probing: bool) -> Result<Self, AudioError> {
        let mut pipeline = Pipeline::new(track, source, graph, false);
        pipeline.probing = probing;
        Ok(Self {
            playback: Playback::new()?,
            fader: Fader::default(),
            pipeline,
            idle: Self::TAIL,
            heard: [0.0; 2],
            likely: 0.0,
        })
    }

    fn mix_into(&mut self, mix: &mut [f32; CHUNK], gain: f32, failed: impl FnMut(String)) {
        let [chunk] = self.playback.next();
        self.idle = if self.playback.active { 0 } else { self.idle.saturating_add(1) };
        if self.idle <= Self::TAIL {
            let out = self.pipeline.process(&chunk, failed);
            self.heard = [chunk, out.speakers].map(|s| peak(&s));
            self.likely = out.speech;
            self.fader.add(mix, &out.speakers, gain);
        }
    }
}

/// One remote participant: the voice, and the sounds beside it.
struct Voice {
    voice: Part,
    sounds: Part,
    /// Either of the two is heard.
    speaking: bool,
}

impl Voice {
    fn new(id: i64, graph: &Graph, probing: bool) -> Result<Self, AudioError> {
        Ok(Self {
            voice: Part::new(Track::Voices, Source::Voice(id), graph, probing)?,
            sounds: Part::new(Track::Sounds, Source::Sounds(id), graph, probing)?,
            speaking: false,
        })
    }

    /// Adds the next 10 ms to `mix`; returns true if `speaking` changed.
    fn mix_into(&mut self, mix: &mut [f32; CHUNK], gains: Gains, mut failed: impl FnMut(String)) -> bool {
        self.voice.mix_into(mix, gains.voice, &mut failed);
        self.sounds.mix_into(mix, gains.sounds, &mut failed);
        let speaking = self.voice.playback.active || self.sounds.playback.active;
        std::mem::replace(&mut self.speaking, speaking) != speaking
    }
}

/// What went into the nodes, and what came out.
fn follow(delays: &Delays, track: Track, pipeline: &Pipeline, speech: f32) {
    for (id, extension, health, probe) in pipeline.probes() {
        if health == Health::Running && !extension.inputs.is_empty() && !extension.outputs.is_empty() {
            delays.heard((track, id.clone()), probe.heard, speech);
        }
    }
}

type OpenedInput = Result<(Input, Resampler), AudioError>;

struct Devices {
    input: Option<(Input, Resampler)>,
    /// Opening a microphone blocks while the system asks for permission, so
    /// it happens on a thread of its own and arrives here.
    opening: Option<mpsc::Receiver<OpenedInput>>,
    /// With a resampler for each side.
    output: Option<(Output, [Resampler; 2])>,
    failed: Arc<AtomicBool>,
}

/// The sound of somebody's stream.
struct Stream {
    /// From the first packet on.
    playback: Option<Playback<2>>,
    gain: f32,
    fader: Fader,
}

impl Stream {
    fn new() -> Self {
        Self { playback: None, gain: 1.0, fader: Fader::default() }
    }

    fn push(&mut self, time: u64, data: Arc<[u8]>) {
        if self.playback.is_none() {
            self.playback = Playback::new().inspect_err(|e| warn!("{e}")).ok();
        }
        if let Some(playback) = &mut self.playback {
            playback.jitter.push(time, data);
        }
    }

    fn mix_into(&mut self, mix: &mut [[f32; CHUNK]; 2]) {
        let Some(playback) = &mut self.playback else { return };
        let factor = self.fader.next(self.gain);
        for (mix, side) in mix.iter_mut().zip(playback.next()) {
            mix.iter_mut().zip(side).enumerate().for_each(|(i, (m, s))| *m += s * factor(i));
        }
    }
}

struct Worker {
    settings: Settings,
    emit: Box<dyn FnMut(AudioEvent) + Send>,
    uplink: Uplink,
    voices: HashMap<i64, Voice>,
    streams: HashMap<u64, Stream>,
    monitor_fader: Fader,
    /// While somebody looks at the nodes.
    delays: Option<Delays>,
    meter: Meter,
    /// Whose voice tells the delays.
    example: Option<i64>,
    echo: EchoCanceller,
    captured: Vec<f32>,
    rendered: [Vec<f32>; 2],
}

impl Worker {
    fn new(settings: Settings, uplink: Uplink, emit: Box<dyn FnMut(AudioEvent) + Send>) -> Self {
        let delays = settings.metered.then(Delays::start);
        Self {
            settings,
            emit,
            uplink,
            voices: HashMap::new(),
            streams: HashMap::new(),
            monitor_fader: Fader::default(),
            delays,
            meter: Meter::new(Track::Voices),
            example: None,
            echo: EchoCanceller::new(),
            captured: vec![],
            rendered: [vec![], vec![]],
        }
    }

    fn open(&mut self) -> Devices {
        let failed = Arc::new(AtomicBool::new(false));
        // Speakers first: a pending microphone prompt can hold up later calls.
        let output = open_output(self.settings.output.as_deref(), failed.clone())
            .and_then(|o| Ok(([Resampler::new(SAMPLE_RATE, o.rate)?, Resampler::new(SAMPLE_RATE, o.rate)?], o)))
            .map(|(r, o)| (o, r))
            .inspect_err(|e| self.report(e))
            .ok();

        let (tx, opening) = mpsc::channel();
        let (name, shared) = (self.settings.input.clone(), failed.clone());
        let spawned = std::thread::Builder::new().name("audio-input".into()).spawn(move || {
            let opened = open_input(name.as_deref(), shared)
                .and_then(|i| Ok((Resampler::new(i.rate, SAMPLE_RATE)?, i)))
                .map(|(r, i)| (i, r));
            let _ = tx.send(opened);
        });
        Devices { input: None, opening: spawned.is_ok().then_some(opening), output, failed }
    }

    /// Either half is useful alone: listening works without a microphone.
    fn report(&mut self, e: &AudioError) {
        error!("{e}");
        (self.emit)(AudioEvent::DeviceError(e.to_string()));
    }

    fn run(mut self, inbox: &mpsc::Receiver<Control>) {
        let mut devices = self.open();
        let mut failed_at: Option<Instant> = None;
        loop {
            let mut next = inbox.recv_timeout(TICK);
            loop {
                match next {
                    Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => break,
                    Ok(c) => {
                        if self.control(c) {
                            drop(devices);
                            devices = self.open();
                            failed_at = None;
                        }
                    }
                }
                next = inbox.try_recv().map_err(|e| match e {
                    mpsc::TryRecvError::Empty => RecvTimeoutError::Timeout,
                    mpsc::TryRecvError::Disconnected => RecvTimeoutError::Disconnected,
                });
            }

            if devices.failed.load(Ordering::Relaxed) {
                let since = *failed_at.get_or_insert_with(Instant::now);
                if since.elapsed() > REOPEN_AFTER {
                    drop(devices);
                    devices = self.open();
                    failed_at = None;
                }
            }
            if let Some(opened) = devices.opening.as_ref().and_then(|o| o.try_recv().ok()) {
                devices.opening = None;
                devices.input = opened.inspect_err(|e| self.report(e)).ok();
            }
            if let Some((input, resampler)) = &mut devices.input {
                self.capture(input, resampler);
            }
            if let Some((output, resamplers)) = &mut devices.output {
                self.render(output, resamplers, devices.input.is_none());
            }
        }
    }

    /// Returns true when the devices must be reopened.
    fn control(&mut self, control: Control) -> bool {
        match control {
            Control::Settings(mut new) => {
                let reopen = new.input != self.settings.input || new.output != self.settings.output;
                // Validate once for all participants. Moving a fader leaves every node alone.
                let changed = new.graph != self.settings.graph;
                if changed {
                    new.graph.check_wires();
                    self.uplink.pipeline.configure(&new.graph);
                    if let Some(echo) = &mut self.uplink.echo {
                        echo.configure(&new.graph);
                    }
                }
                self.uplink.configure(&new);
                if changed || new.metered != self.settings.metered {
                    for pipeline in
                        self.voices.values_mut().flat_map(|v| [&mut v.voice.pipeline, &mut v.sounds.pipeline])
                    {
                        if changed {
                            pipeline.configure(&new.graph);
                        }
                        pipeline.probing = new.metered;
                    }
                }
                self.measure(&new);
                self.settings = new;
                return reopen;
            }
            Control::Packet { source, time, data } => {
                if let Some(v) = self.voice(source) {
                    v.voice.playback.jitter.push(time, data);
                }
            }
            Control::Sounds { source, time, data } => {
                if let Some(v) = self.voice(source) {
                    v.sounds.playback.jitter.push(time, data);
                }
            }
            Control::Remove(source) => {
                self.voices.remove(&source);
            }
            Control::Stream { id, time, data } => self.streams.entry(id).or_insert_with(Stream::new).push(time, data),
            Control::StreamGain(id, gain) => self.streams.entry(id).or_insert_with(Stream::new).gain = gain,
            Control::StreamStop(id) => drop(self.streams.remove(&id)),
            Control::Message { id, message } => {
                if !self.settings.muted {
                    self.uplink.pipeline.message(&id, message);
                }
            }
            Control::Stop => {}
        }
        false
    }

    /// Delays are kept until the node, or its settings, change.
    fn measure(&mut self, new: &Settings) {
        if !new.metered {
            self.delays = None;
            return;
        }
        let Some(delays) = &mut self.delays else {
            self.delays = Some(Delays::start());
            self.uplink.meter = Meter::new(Track::Microphone);
            self.meter = Meter::new(Track::Voices);
            return;
        };
        let old = &self.settings.graph;
        for slot in new.graph.nodes.iter().filter(|s| old.slot(&s.id) != Some(s)) {
            for track in [Track::Microphone, Track::Voices] {
                delays.forget((track, slot.id.as_str().into()));
            }
        }
        if self.settings.check != new.check {
            delays.interrupted(Track::Voices);
        }
    }

    /// After every block of the microphone.
    fn meter_uplink(&mut self) {
        let Some(delays) = &mut self.delays else { return };
        let speech = self.uplink.speech;
        follow(delays, Track::Microphone, &self.uplink.pipeline, speech);
        if let Some(echo) = &self.uplink.echo {
            follow(delays, Track::Voices, echo, speech);
        }
        if let Some(meters) = self.uplink.meter.tick(std::iter::once(&mut self.uplink.pipeline), delays) {
            (self.emit)(AudioEvent::Meters(meters));
        }
    }

    /// After every block for the speakers.
    fn meter_voices(&mut self) {
        let Some(delays) = &mut self.delays else { return };
        for sounds in self.voices.values().map(|v| &v.sounds).filter(|p| p.idle == 0) {
            self.meter.level(graph::PEOPLE_SOUNDS, sounds.heard[0]);
            self.meter.level(graph::SPEAKERS, sounds.heard[1]);
        }
        for voice in self.voices.values().map(|v| &v.voice).filter(|p| p.idle == 0) {
            self.meter.level(graph::PEOPLE, voice.heard[0]);
            self.meter.level(graph::SPEAKERS, voice.heard[1]);
        }
        if self.uplink.echo.is_some() {
            self.meter.level(graph::PEOPLE, self.uplink.echoed[0]);
            self.meter.level(graph::SPEAKERS, self.uplink.echoed[1]);
        } else {
            // One voice is enough, as the nodes are the same for all.
            let talks = |v: &Voice| v.voice.idle <= Part::TAIL;
            if !self.example.and_then(|e| self.voices.get(&e)).is_some_and(talks) {
                let next = self.voices.iter().find(|(_, v)| v.voice.idle == 0).map(|(source, _)| *source);
                if std::mem::replace(&mut self.example, next) != next {
                    delays.interrupted(Track::Voices);
                }
            }
            if let Some(Voice { voice, .. }) = self.example.and_then(|e| self.voices.get(&e)) {
                follow(delays, Track::Voices, &voice.pipeline, voice.likely);
            }
        }
        let voices = self.voices.values_mut().flat_map(|v| [&mut v.voice.pipeline, &mut v.sounds.pipeline]);
        let voices = voices.chain(&mut self.uplink.echo);
        if let Some(meters) = self.meter.tick(voices, delays) {
            (self.emit)(AudioEvent::Meters(meters));
        }
    }

    /// Somebody who is heard for the first time joins the mix here.
    fn voice(&mut self, source: i64) -> Option<&mut Voice> {
        match self.voices.entry(source) {
            Entry::Occupied(known) => Some(known.into_mut()),
            Entry::Vacant(new) => Voice::new(source, &self.settings.graph, self.settings.metered)
                .inspect_err(|e| warn!("{e}"))
                .ok()
                .map(|v| new.insert(v)),
        }
    }

    fn capture(&mut self, input: &mut Input, resampler: &mut Resampler) {
        let available = input.ring.slots();
        if let Ok(chunk) = input.ring.read_chunk(available) {
            let (a, b) = chunk.as_slices();
            for part in [a, b] {
                if let Err(e) = resampler.process(part, &mut self.captured) {
                    warn!("{e}");
                }
            }
            chunk.commit_all();
        }
        let whole = self.captured.len() / CHUNK * CHUNK;
        let mut captured = std::mem::take(&mut self.captured);
        for chunk in captured[..whole].as_chunks_mut::<CHUNK>().0 {
            self.echo.captured(chunk);
            self.uplink.push(chunk, &mut self.emit);
            self.meter_uplink();
        }
        captured.drain(..whole);
        self.captured = captured;
    }

    /// `silent`: there is no microphone, so the speakers' clock drives the
    /// uplink, and sounds of plugins can still be heard by others.
    fn render(&mut self, output: &mut Output, resamplers: &mut [Resampler; 2], silent: bool) {
        // Keep two device blocks (at least 20 ms) queued: one being played and
        // one to survive a late wakeup of this thread.
        let block = output.block.load(Ordering::Relaxed);
        let target = (2 * block).max(output.rate as usize / 50);
        let capacity = output.ring.buffer().capacity();
        while capacity - output.ring.slots() < target.min(capacity / 2) {
            let mut mix = [0.0f32; CHUNK];
            for (source, voice) in &mut self.voices {
                let gains = self.settings.gains.get(source).copied().unwrap_or_default();
                if voice.mix_into(&mut mix, gains, |e| (self.emit)(AudioEvent::NodeError(e))) {
                    (self.emit)(AudioEvent::Speaking { source: Some(*source), speaking: voice.speaking });
                }
            }
            if silent {
                self.uplink.push(&[0.0; CHUNK], &mut self.emit);
                self.meter_uplink();
            }
            self.meter_voices();
            let mut own = [0.0; CHUNK];
            self.uplink.monitor.mix(&mut own);
            self.monitor_fader.add(&mut mix, &own, self.settings.monitor_gain);
            // Heard even by those who hear nobody else.
            let mut checked = [0.0; CHUNK];
            self.uplink.own.mix(&mut checked);
            // Taken in any case, so that nothing piles up.
            let mut streams = [[0.0; CHUNK]; 2];
            self.streams.values_mut().for_each(|s| s.mix_into(&mut streams));
            let sides = streams.map(|side| -> [f32; CHUNK] {
                std::array::from_fn(|i| {
                    let others = if self.settings.deafened { 0.0 } else { mix[i] + side[i] };
                    soft_clip(others + checked[i])
                })
            });
            self.echo.played(&std::array::from_fn::<_, CHUNK, _>(|i| f32::midpoint(sides[0][i], sides[1][i])));
            for ((side, resampler), rendered) in sides.iter().zip(&mut *resamplers).zip(&mut self.rendered) {
                rendered.clear();
                if let Err(e) = resampler.process(side, rendered) {
                    warn!("{e}");
                    return;
                }
            }
            let [left, right] = &self.rendered;
            for (l, r) in left.iter().zip(right) {
                let _ = output.ring.push([*l, *r]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StreamEncoder;
    use crate::testing::{BEEPER, beeper, slot};

    #[test]
    fn changing_meters_and_wires_updates_existing_pipelines() {
        let mut settings = Settings { graph: Graph::plain(), ..Settings::default() };
        let uplink = Uplink::new(&settings).unwrap();
        let mut worker = Worker::new(settings.clone(), uplink, Box::new(|_| {}));
        assert!(worker.uplink.pipeline.has_voice());
        assert!(!worker.voice(1).unwrap().voice.pipeline.probing);
        settings.metered = true;
        settings.check = Some(Check { as_other: true, hear: false });
        assert!(!worker.control(Control::Settings(settings.clone())));
        assert!(worker.uplink.echo.as_ref().unwrap().probing);
        let remote = worker.voice(1).unwrap();
        assert!(remote.voice.pipeline.probing && remote.sounds.pipeline.probing);
        settings.graph.wires.clear();
        settings.check = None;
        assert!(!worker.control(Control::Settings(settings)));
        assert!(!worker.uplink.pipeline.has_voice());
        assert!(worker.uplink.echo.is_none());
    }

    /// Encoder → lossy "network" → jitter buffer → decoder, without devices.
    #[test]
    fn speech_path_survives_loss() {
        let settings = Settings { graph: Graph::plain(), only_speech: false, ..Settings::default() };
        let mut uplink = Uplink::new(&settings).unwrap();
        let mut packets = vec![];
        for i in 0..200u32 {
            let chunk: [f32; CHUNK] = std::array::from_fn(|n| {
                ((i as usize * CHUNK + n) as f32 * 300.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.3
            });
            uplink.push(&chunk, &mut |e| {
                if let AudioEvent::Packet { time, data } = e {
                    packets.push((time, data));
                }
            });
        }
        assert_eq!(packets.len(), 100);
        assert!(packets.windows(2).all(|w| w[1].0 - w[0].0 == FRAME as u64));

        let mut voice = Voice::new(1, &Graph::plain(), false).unwrap();
        let mut energy = vec![];
        for (i, (time, data)) in packets.into_iter().enumerate() {
            if i % 10 != 5 {
                voice.voice.playback.jitter.push(time, data);
            }
            for _ in 0..2 {
                let mut mix = [0.0; CHUNK];
                voice.mix_into(&mut mix, Gains::default(), |e| panic!("{e}"));
                energy.push((mix.iter().map(|s| s * s).sum::<f32>() / CHUNK as f32).sqrt());
            }
        }
        assert!(voice.speaking);
        // RMS of a 0.3 sine is 0.21. A pure tone dips while the decoder re-locks
        // its phase after a loss, so check the average, not each chunk.
        let mean = energy[4..].iter().sum::<f32>() / (energy.len() - 4) as f32;
        assert!(mean > 0.15, "too quiet: {mean}");
    }

    /// Left and right carry different tones: they must neither mix nor swap.
    #[test]
    fn the_sound_of_a_screen_stays_stereo() {
        let mut encoder = StreamEncoder::new().unwrap();
        let mut playback = Playback::<2>::new().unwrap();
        let start = Instant::now();
        let mut heard = [vec![], vec![]];
        for i in 0..100usize {
            let tone = |n: usize, hz: f32| ((i * 512 + n) as f32 * hz * std::f32::consts::TAU / 48_000.0).sin() * 0.3;
            // Not in whole packets, as systems deliver it.
            let samples: Vec<f32> = (0..512).flat_map(|n| [tone(n, 300.0), tone(n, 2000.0)]).collect();
            let now = start + Duration::from_micros(i as u64 * 512_000 / 48);
            encoder.push(&samples, now, |time, data| {
                playback.jitter.push(time, data);
                for _ in 0..2 {
                    let sides = playback.next();
                    heard.iter_mut().zip(sides).for_each(|(h, s)| h.extend(s));
                }
            });
        }
        assert!(playback.active);
        for (side, expected) in heard.iter().zip([300.0, 2000.0]) {
            let body = &side[side.len() / 4..];
            let rms = (body.iter().map(|s| s * s).sum::<f32>() / body.len() as f32).sqrt();
            let hz =
                body.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count() as f32 * 48_000.0 / body.len() as f32;
            assert!((rms - 0.212).abs() < 0.02 && (hz - expected).abs() < 20.0, "{rms} at {hz} Hz");
        }
    }

    #[test]
    fn streams_sound_together_each_with_its_own_volume() {
        let (control, inbox) = mpsc::channel();
        let players = [7, 8].map(|id| StreamPlayer { id, control: control.clone() });
        let settings = Settings { graph: Graph::plain(), ..Settings::default() };
        let mut worker = Worker::new(settings.clone(), Uplink::new(&settings).unwrap(), Box::new(|_| {}));
        // One is on the left, the other one on the right.
        let packets = [0, 1].map(|side| {
            let tone = |i: usize| (i as f32 * 400.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.3;
            let samples: Vec<_> =
                (0..100 * FRAME).flat_map(|i| [0, 1].map(|s| if s == side { tone(i) } else { 0.0 })).collect();
            let mut packets = vec![];
            StreamEncoder::new().unwrap().push(&samples, Instant::now(), |time, data| packets.push((time, data)));
            packets
        });
        // How loud both sides are, without the first moments.
        let heard = |worker: &mut Worker, players: &[Option<&StreamPlayer>; 2], range: std::ops::Range<usize>| {
            let (mut power, settled) = ([0.0; 2], range.start + 25);
            for n in range {
                for (player, packets) in players.iter().zip(&packets) {
                    let (time, data) = packets[n].clone();
                    player.inspect(|p| p.play(time, data));
                }
                inbox.try_iter().for_each(|c| assert!(!worker.control(c)));
                for _ in 0..2 {
                    let mut mix = [[0.0; CHUNK]; 2];
                    worker.streams.values_mut().for_each(|s| s.mix_into(&mut mix));
                    if n >= settled {
                        power.iter_mut().zip(mix).for_each(|(p, side)| *p += side.iter().map(|s| s * s).sum::<f32>());
                    }
                }
            }
            power.map(|p: f32| (p / (25 * FRAME) as f32).sqrt())
        };
        players[1].gain()(0.5);
        let [first, second] = players;
        let [left, right] = heard(&mut worker, &[Some(&first), Some(&second)], 0..50);
        assert!((left - 0.212).abs() < 0.03 && (right - 0.106).abs() < 0.03, "{left} and {right}");
        drop(first);
        let [left, right] = heard(&mut worker, &[None, Some(&second)], 50..100);
        assert!(left < 0.01 && (right - 0.106).abs() < 0.03, "{left} and {right}");
        drop(second);
        inbox.try_iter().for_each(|c| assert!(!worker.control(c)));
        assert!(worker.streams.is_empty());
    }

    #[test]
    fn every_voice_has_its_own_nodes_until_it_falls_silent() {
        let mut uplink =
            Uplink::new(&Settings { graph: Graph::plain(), only_speech: false, ..Settings::default() }).unwrap();
        let mut packets = vec![];
        for _ in 0..20 {
            uplink.push(&[0.0; CHUNK], &mut |e| {
                if let AudioEvent::Packet { time, data } = e {
                    packets.push((time, data));
                }
            });
        }
        let graph = Graph::chain(Track::Voices, [slot("clarity")]);
        let mut voices = [1, 2].map(|id| Voice::new(id, &graph, false).unwrap());
        let mut ran = [0; 2];
        for i in 0..200 {
            if let Some((time, data)) = packets.get(i / 2).filter(|_| i % 2 == 0) {
                voices[0].voice.playback.jitter.push(*time, data.clone());
            }
            for (voice, ran) in voices.iter_mut().zip(&mut ran) {
                voice.mix_into(&mut [0.0; CHUNK], Gains::default(), |e| panic!("{e}"));
                *ran += i32::from(voice.voice.pipeline.take_ran());
                assert!(!voice.sounds.pipeline.take_ran());
            }
        }
        // While the voice is there, and for the tail after it.
        assert!((60..90).contains(&ran[0]) && ran[1] == 0, "{ran:?} blocks");
    }

    #[test]
    fn muting_stops_packets_but_not_the_clock() {
        let mut uplink =
            Uplink::new(&Settings { muted: true, graph: Graph::plain(), only_speech: false, ..Settings::default() })
                .unwrap();
        let mut sent = 0;
        for _ in 0..20 {
            uplink.push(&[0.1; CHUNK], &mut |e| sent += i32::from(matches!(e, AudioEvent::Packet { .. })));
        }
        assert_eq!(sent, 0);
        assert_eq!(uplink.time, 10 * FRAME as u64);
    }

    #[test]
    fn everything_somebody_sends_has_its_own_volume() {
        let record = |level: f32| {
            let mut out = Outgoing::new(Application::Audio, Signal::Music, SOUNDS_BITRATE).unwrap();
            let tone = |i: usize| (i as f32 * 1000.0 * std::f32::consts::TAU / 48_000.0).sin() * level;
            let packets: Vec<_> = (0..50)
                .map(|n| {
                    for c in 0..2 {
                        out.push(&std::array::from_fn(|i| tone((n * 2 + c) * CHUNK + i)), true);
                    }
                    (n as u64 * FRAME as u64, out.packet(false).unwrap())
                })
                .collect();
            packets
        };
        let (voice, sounds) = (record(0.1), record(0.4));
        let rms = |gains: Gains| {
            let mut v = Voice::new(1, &Graph::plain(), false).unwrap();
            let mut heard = vec![];
            for i in 0..100 {
                if i % 2 == 0 {
                    v.voice.playback.jitter.push(voice[i / 2].0, voice[i / 2].1.clone());
                    v.sounds.playback.jitter.push(sounds[i / 2].0, sounds[i / 2].1.clone());
                }
                let mut mix = [0.0; CHUNK];
                v.mix_into(&mut mix, gains, |e| panic!("{e}"));
                heard.extend(mix);
            }
            assert!(v.speaking);
            let body = &heard[heard.len() / 2..];
            (body.iter().map(|s| s * s).sum::<f32>() / body.len() as f32).sqrt() * std::f32::consts::SQRT_2
        };
        for (gains, expected) in [((1.0, 0.0), 0.1), ((0.0, 1.0), 0.4), ((2.0, 0.0), 0.2), ((0.0, 0.0), 0.0)] {
            let level = rms(Gains { voice: gains.0, sounds: gains.1 });
            assert!((level - expected).abs() < 0.02, "{gains:?}: {level}");
        }
    }

    #[test]
    fn a_new_volume_is_reached_without_a_jump() {
        let (mut fader, mut heard) = (Fader::default(), vec![]);
        for gain in [1.0, 0.0, 0.0, 4.0] {
            let mut mix = [0.0; CHUNK];
            fader.add(&mut mix, &[1.0; CHUNK], gain);
            heard.extend(mix);
        }
        // The first volume holds from the start.
        assert_eq!((heard[0], heard[2 * CHUNK - 1], heard[4 * CHUNK - 1]), (1.0, 0.0, 4.0));
        assert!(heard.windows(2).all(|w| (w[1] - w[0]).abs() < 0.01));
    }

    fn with_beeper(level: f32, muted: bool) -> Settings {
        let graph = Graph::chain(Track::Microphone, [beeper(level)]);
        Settings { graph, muted, ..Settings::default() }
    }

    fn beeping(level: f32, file: &'static str) -> Uplink {
        let mut uplink = Uplink::new(&with_beeper(level, false)).unwrap();
        uplink.pipeline = uplink.pipeline.ready();
        uplink.pipeline.message(BEEPER, Box::new(file));
        uplink
    }

    /// The gate is closed, and the microphone is noisy: others must hear the
    /// sound and only the sound.
    #[test]
    fn a_sound_is_sent_without_speech_and_without_microphone_noise() {
        let mut uplink = beeping(1.0, "0-100");
        let (mut packets, mut speaking) = (vec![], vec![]);
        let mut seed = 1u32;
        for _ in 0..200 {
            let noise: [f32; CHUNK] = std::array::from_fn(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 16) as f32 / 655_360.0 - 0.05
            });
            uplink.push(&noise, &mut |e| match e {
                AudioEvent::Packet { .. } => panic!("the gate is closed"),
                AudioEvent::Sounds { data, .. } => packets.push(data),
                AudioEvent::Speaking { speaking: s, .. } => speaking.push(s),
                _ => {}
            });
        }
        // And 300 ms of silence after it.
        assert_eq!(packets.len(), 50 + Hold::BLOCKS as usize / 2);
        assert_eq!(speaking, [true, false]);
        let mut decoder = Decoder::new(SAMPLE_RATE, Channels::Mono).unwrap();
        let mut pcm = [0.0; FRAME];
        for p in packets {
            decoder.decode_float(&p, &mut pcm, false).unwrap();
            assert!(pcm.iter().all(|s| s.abs() < 0.03), "the noise is heard");
        }
    }

    #[test]
    fn a_sound_arrives_at_its_own_pitch_and_level() {
        let mut uplink = beeping(30.0, "440-100");
        let mut decoder = Decoder::new(SAMPLE_RATE, Channels::Mono).unwrap();
        let mut heard = vec![];
        for _ in 0..100 {
            uplink.push(&[0.0; CHUNK], &mut |e| {
                if let AudioEvent::Sounds { data, .. } = e {
                    let mut pcm = [0.0; FRAME];
                    decoder.decode_float(&data, &mut pcm, false).unwrap();
                    heard.extend(pcm);
                }
            });
        }
        let body = &heard[heard.len() / 4..];
        let rms = (body.iter().map(|s| s * s).sum::<f32>() / body.len() as f32).sqrt();
        assert!((rms - 0.212).abs() < 0.02, "level {rms}");
        let crossings = body.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count() as f32;
        let hz = crossings * 48_000.0 / body.len() as f32;
        assert!((hz - 440.0).abs() < 5.0, "pitch {hz}");
    }

    /// Noise that is taken for speech or not does not matter here: the gate is off.
    #[test]
    fn a_check_is_heard_by_the_user_and_nobody_else() {
        let record = |as_other, hear| {
            let mut settings = with_beeper(50.0, true);
            settings.only_speech = false;
            let clarity = settings.graph.add("clarity");
            settings.graph.put_into(&clarity, &graph::Wire::between(graph::PEOPLE, graph::SPEAKERS));
            let mut uplink = Uplink::new(&settings).unwrap();
            uplink.pipeline = uplink.pipeline.ready();
            settings.check = Some(Check { as_other, hear });
            settings.muted = false;
            uplink.configure(&settings);
            let mut heard = vec![];
            for i in 0..100usize {
                let tone = |n: usize| ((i * CHUNK + n) as f32 * 0.02).sin() * 0.3;
                uplink.push(&std::array::from_fn(tone), &mut |e| panic!("{e:?}"));
                // Changes do not interrupt it.
                uplink.configure(&settings);
                let mut out = [0.0; CHUNK];
                uplink.own.mix(&mut out);
                heard.extend(out);
            }
            // It is over: the others hear the user again.
            settings.check = None;
            uplink.configure(&settings);
            let mut sent = 0;
            for _ in 0..10 {
                uplink.push(&[0.1; CHUNK], &mut |e| sent += i32::from(matches!(e, AudioEvent::Packet { .. })));
            }
            assert_eq!(sent, 5);
            heard
        };
        let [mine, theirs] = [false, true].map(|as_other| record(as_other, true));
        assert!((mine[5 * CHUNK + 77] - (77.0f32 * 0.02).sin() * 0.3).abs() < 1e-6);
        assert!(theirs.iter().any(|s| s.abs() > 0.1) && theirs != mine);
        assert!(record(false, false).iter().all(|s| *s == 0.0));
    }

    #[test]
    fn a_voice_without_a_wire_is_not_sent() {
        let graph = Graph { wires: vec![], nodes: vec![] };
        let settings = Settings { graph, only_speech: false, ..Settings::default() };
        let mut uplink = Uplink::new(&settings).unwrap();
        for _ in 0..10 {
            uplink.push(&[0.1; CHUNK], &mut |e| panic!("{e:?}"));
        }
    }

    #[test]
    fn muting_silences_sounds() {
        let mut uplink = beeping(30.0, "440-100");
        uplink.configure(&with_beeper(30.0, true));
        let mut sent = 0;
        for _ in 0..20 {
            uplink.push(&[0.0; CHUNK], &mut |e| sent += i32::from(matches!(e, AudioEvent::Sounds { .. })));
        }
        assert_eq!(sent, 0);
    }
}
