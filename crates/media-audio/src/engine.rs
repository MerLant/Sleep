use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use sleep_plugin::{Block, MAX_CHANNELS, soft_clip};
use tracing::{debug, error, warn};

use crate::device::{Input, Output, open_input, open_output};
use crate::dsp::{EchoCanceller, Resampler};
use crate::extension::{Active, CLARITY, GATE, RNNOISE};
use crate::jitter::{JitterBuffer, Playout};
use crate::pipeline::{Monitor, Pipeline};
use crate::{AudioError, CHUNK, FRAME, SAMPLE_RATE};

const TICK: Duration = Duration::from_millis(5);
const REOPEN_AFTER: Duration = Duration::from_secs(1);
/// Transparent for speech at 48 kHz mono.
const VOICE_BITRATE: i32 = 48_000;
/// Mono as well, but music.
const SOUNDS_BITRATE: i32 = 64_000;
/// Longest Opus packet: 120 ms.
const MAX_DECODED: usize = 5760;

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub input: Option<String>,
    pub output: Option<String>,
    /// The nodes from the microphone to the encoder, in this order.
    pub extensions: Vec<Active>,
    /// The nodes every received voice goes through.
    pub voices: Vec<Active>,
    /// How loud everyone is. Who is missing stays as they are.
    pub gains: HashMap<i64, Gains>,
    /// The same for the watched screen,
    pub screen_gain: f32,
    /// and for what the user hears of their own nodes.
    pub monitor_gain: f32,
    pub muted: bool,
    pub deafened: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let chain =
            |ids: &[&str]| ids.iter().map(|id| Active { id: (*id).into(), values: Default::default() }).collect();
        let (extensions, voices) = (chain(&[RNNOISE, GATE]), chain(&[CLARITY]));
        Self {
            input: None,
            output: None,
            extensions,
            voices,
            gains: HashMap::new(),
            screen_gain: 1.0,
            monitor_gain: 1.0,
            muted: false,
            deafened: false,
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
    /// One of the clips that go beside the voice, on the same clock.
    Sounds { time: u64, data: Arc<[u8]> },
    /// `None` is the local user.
    Speaking { source: Option<i64>, speaking: bool },
    /// The device could not be opened; the engine keeps retrying.
    DeviceError(String),
    /// A node stopped working; the signal now passes it by.
    NodeError(String),
}

enum Control {
    Settings(Settings),
    Packet { source: i64, time: u64, data: Arc<[u8]> },
    Sounds { source: i64, time: u64, data: Arc<[u8]> },
    Remove(i64),
    Screen { time: u64, data: Arc<[u8]> },
    ScreenStop,
    OpenFile { id: String, path: PathBuf },
    StopSounds,
    Stop,
}

/// Handle to the audio thread. Dropping it stops the devices.
pub struct AudioEngine {
    control: mpsc::Sender<Control>,
    thread: Option<JoinHandle<()>>,
}

impl AudioEngine {
    /// `on_event` runs on the audio thread and must not block.
    pub fn start(settings: Settings, on_event: impl FnMut(AudioEvent) + Send + 'static) -> Result<Self, AudioError> {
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

    /// Queues a received Opus packet of a clip that somebody plays.
    pub fn play_sounds(&self, source: i64, time: u64, data: Arc<[u8]>) {
        let _ = self.control.send(Control::Sounds { source, time, data });
    }

    /// Queues a received Opus packet of the watched screen.
    pub fn play_screen(&self, time: u64, data: Arc<[u8]>) {
        let _ = self.control.send(Control::Screen { time, data });
    }

    /// Falls silent. The next packet belongs to another screen.
    pub fn stop_screen(&self) {
        let _ = self.control.send(Control::ScreenStop);
    }

    pub fn player(&self) -> Player {
        Player(self.control.clone())
    }

    pub fn remove(&self, source: i64) {
        let _ = self.control.send(Control::Remove(source));
    }
}

/// Starts sounds in the engine it came from; cheap to clone.
#[derive(Clone)]
pub struct Player(mpsc::Sender<Control>);

impl Player {
    /// Hands a file to an extension. Ignored while the extension is off or
    /// the user is muted.
    pub fn open_file(&self, id: &str, path: PathBuf) {
        let _ = self.0.send(Control::OpenFile { id: id.into(), path });
    }

    pub fn stop(&self) {
        let _ = self.0.send(Control::StopSounds);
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
    monitor: Monitor,
    muted: bool,
    time: u64,
    was_sending: bool,
}

impl Uplink {
    fn new(settings: &Settings) -> Result<Self, AudioError> {
        Ok(Self {
            voice: Outgoing::new(Application::Voip, Signal::Voice, VOICE_BITRATE)?,
            sounds: Outgoing::new(Application::Audio, Signal::Music, SOUNDS_BITRATE)?,
            pipeline: Pipeline::new(&settings.extensions),
            monitor: Monitor::default(),
            muted: settings.muted,
            time: 0,
            was_sending: false,
        })
    }

    fn configure(&mut self, settings: &Settings) {
        self.muted = settings.muted;
        self.pipeline.configure(&settings.extensions);
        if self.muted {
            self.stop();
        }
    }

    fn stop(&mut self) {
        self.pipeline.stop();
        self.monitor = Monitor::default();
    }

    /// Processes one 10 ms chunk; every second call may emit packets.
    fn push(&mut self, chunk: &[f32; CHUNK], emit: &mut dyn FnMut(AudioEvent)) {
        let block = self.pipeline.process(chunk, |e| emit(AudioEvent::NodeError(e)));
        self.monitor.push(&block);
        self.voice.push(&block.samples[0], block.has(Block::ACTIVE));
        // Several clips at once may be too loud together.
        self.sounds.push(&block.sounds[0].map(soft_clip), block.has(Block::SOUNDS));
        if self.voice.frame.len() < FRAME {
            return;
        }
        // Muting is decided here, where no node can get around it.
        let (voice, sounds) = (self.voice.packet(self.muted), self.sounds.packet(self.muted));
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
            let mut buf = [0.0f32; MAX_DECODED * MAX_CHANNELS];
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

/// One remote participant: the voice, and the clips beside it, which are played as
/// they are.
struct Voice {
    playback: Playback<1>,
    sounds: Playback<1>,
    faders: [Fader; 2],
    pipeline: Pipeline,
    /// Blocks since the voice was last heard.
    idle: u32,
    /// Either of the two is heard.
    speaking: bool,
}

impl Voice {
    /// Silence that still goes through the nodes, for what they hold back: 500 ms.
    const TAIL: u32 = 50;

    fn new(nodes: &[Active]) -> Result<Self, AudioError> {
        Ok(Self {
            playback: Playback::new()?,
            sounds: Playback::new()?,
            faders: Default::default(),
            pipeline: Pipeline::new(nodes),
            idle: Self::TAIL,
            speaking: false,
        })
    }

    /// Adds the next 10 ms to `mix`; returns true if `speaking` changed.
    fn mix_into(&mut self, mix: &mut [f32; CHUNK], gains: Gains, failed: impl FnMut(String)) -> bool {
        let ([chunk], [sounds]) = (self.playback.next(), self.sounds.next());
        let [voice_fader, sounds_fader] = &mut self.faders;
        self.idle = if self.playback.active { 0 } else { self.idle.saturating_add(1) };
        if self.idle <= Self::TAIL {
            let block = self.pipeline.process(&chunk, failed);
            voice_fader.add(mix, &block.samples[0], gains.voice);
        }
        sounds_fader.add(mix, &sounds, gains.sounds);
        let speaking = self.playback.active || self.sounds.active;
        std::mem::replace(&mut self.speaking, speaking) != speaking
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

struct Worker {
    settings: Settings,
    emit: Box<dyn FnMut(AudioEvent) + Send>,
    uplink: Uplink,
    voices: HashMap<i64, Voice>,
    /// The sound of the watched screen.
    screen: Option<Playback<2>>,
    screen_fader: Fader,
    monitor_fader: Fader,
    echo: EchoCanceller,
    captured: Vec<f32>,
    rendered: [Vec<f32>; 2],
}

impl Worker {
    fn new(settings: Settings, uplink: Uplink, emit: Box<dyn FnMut(AudioEvent) + Send>) -> Self {
        Self {
            settings,
            emit,
            uplink,
            voices: HashMap::new(),
            screen: None,
            screen_fader: Fader::default(),
            monitor_fader: Fader::default(),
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
            Control::Settings(new) => {
                let reopen = new.input != self.settings.input || new.output != self.settings.output;
                self.uplink.configure(&new);
                self.voices.values_mut().for_each(|v| v.pipeline.configure(&new.voices));
                self.settings = new;
                return reopen;
            }
            Control::Packet { source, time, data } => {
                if let Some(v) = self.voice(source) {
                    v.playback.jitter.push(time, data);
                }
            }
            Control::Sounds { source, time, data } => {
                if let Some(v) = self.voice(source) {
                    v.sounds.jitter.push(time, data);
                }
            }
            Control::Remove(source) => {
                self.voices.remove(&source);
            }
            Control::Screen { time, data } => {
                if self.screen.is_none() {
                    self.screen = Playback::new().inspect_err(|e| warn!("{e}")).ok();
                }
                if let Some(screen) = &mut self.screen {
                    screen.jitter.push(time, data);
                }
            }
            Control::ScreenStop => self.screen = None,
            Control::OpenFile { id, path } => {
                if !self.settings.muted {
                    self.uplink.pipeline.open_file(&id, path);
                }
            }
            Control::StopSounds => self.uplink.stop(),
            Control::Stop => {}
        }
        false
    }

    /// Somebody who is heard for the first time joins the mix here.
    fn voice(&mut self, source: i64) -> Option<&mut Voice> {
        match self.voices.entry(source) {
            Entry::Occupied(known) => Some(known.into_mut()),
            Entry::Vacant(new) => {
                Voice::new(&self.settings.voices).inspect_err(|e| warn!("{e}")).ok().map(|v| new.insert(v))
            }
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
        for chunk in self.captured[..whole].as_chunks_mut::<CHUNK>().0 {
            self.echo.captured(chunk);
            self.uplink.push(chunk, &mut self.emit);
        }
        self.captured.drain(..whole);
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
            }
            let mut own = [0.0; CHUNK];
            self.uplink.monitor.mix(&mut own);
            self.monitor_fader.add(&mut mix, &own, self.settings.monitor_gain);
            // Taken in any case, so that nothing piles up.
            let screen = self.screen.as_mut().map_or([[0.0; CHUNK]; 2], Playback::next);
            let factor = self.screen_fader.next(self.settings.screen_gain);
            let sides =
                screen.map(|side| -> [f32; CHUNK] {
                    std::array::from_fn(|i| {
                        if self.settings.deafened { 0.0 } else { soft_clip(mix[i] + side[i] * factor(i)) }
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
    use crate::ScreenEncoder;
    use crate::testing::{BEEPER, beeper};

    /// Encoder → lossy "network" → jitter buffer → decoder, without devices.
    #[test]
    fn speech_path_survives_loss() {
        let settings = Settings { extensions: vec![], ..Settings::default() };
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

        let mut voice = Voice::new(&[]).unwrap();
        let mut energy = vec![];
        for (i, (time, data)) in packets.into_iter().enumerate() {
            if i % 10 != 5 {
                voice.playback.jitter.push(time, data);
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
        let mut encoder = ScreenEncoder::new().unwrap();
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

    /// Runs `blocks` through a voice; one packet lasts two of them.
    fn hear(voice: &mut Voice, packets: &[(u64, Arc<[u8]>)], blocks: usize) -> Vec<f32> {
        let mut heard = vec![];
        for i in 0..blocks {
            if let Some((time, data)) = packets.get(i / 2).filter(|_| i % 2 == 0) {
                voice.playback.jitter.push(*time, data.clone());
            }
            let mut mix = [0.0; CHUNK];
            voice.mix_into(&mut mix, Gains::default(), |e| panic!("{e}"));
            heard.extend(mix);
        }
        heard
    }

    #[test]
    fn every_voice_has_its_own_nodes_until_it_falls_silent() {
        let mut uplink = Uplink::new(&Settings { extensions: vec![], ..Settings::default() }).unwrap();
        let mut packets = vec![];
        for _ in 0..20 {
            uplink.push(&[0.0; CHUNK], &mut |e| {
                if let AudioEvent::Packet { time, data } = e {
                    packets.push((time, data));
                }
            });
        }
        let mut voices = [(); 2].map(|()| Voice::new(&[beeper(50.0, 0.0)]).unwrap());
        for v in &mut voices {
            v.pipeline = std::mem::replace(&mut v.pipeline, Pipeline::new(&[])).ready();
        }
        voices[0].pipeline.open_file(BEEPER, "/0-1000".into());
        let [first, second] = voices.each_mut().map(|v| hear(v, &packets, 200));
        assert!(second.iter().all(|s| s.abs() < 1e-3));
        // Sounds while the voice is there, and for the tail after it.
        let sounding = first.iter().filter(|s| **s > 0.4).count() / CHUNK;
        assert!((60..90).contains(&sounding), "{sounding} blocks");
        assert_eq!(first.last(), Some(&0.0));
    }

    #[test]
    fn muting_stops_packets_but_not_the_clock() {
        let mut uplink = Uplink::new(&Settings { muted: true, extensions: vec![], ..Settings::default() }).unwrap();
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
            let mut v = Voice::new(&[]).unwrap();
            let mut heard = vec![];
            for i in 0..100 {
                if i % 2 == 0 {
                    v.playback.jitter.push(voice[i / 2].0, voice[i / 2].1.clone());
                    v.sounds.jitter.push(sounds[i / 2].0, sounds[i / 2].1.clone());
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
        let gate = Active { id: GATE.into(), values: Default::default() };
        Settings { extensions: vec![gate, beeper(level, 1.0)], muted, ..Settings::default() }
    }

    fn beeping(level: f32, file: &str) -> Uplink {
        let mut uplink = Uplink::new(&with_beeper(level, false)).unwrap();
        uplink.pipeline = uplink.pipeline.ready();
        uplink.pipeline.open_file(BEEPER, file.into());
        uplink
    }

    /// The gate is closed, and the microphone is noisy: others must hear the
    /// clip and only the clip.
    #[test]
    fn a_sound_is_sent_without_speech_and_without_microphone_noise() {
        let mut uplink = beeping(0.0, "/0-100-beside");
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
        assert_eq!(packets.len(), 50);
        assert_eq!(speaking, [true, false]);
        let mut decoder = Decoder::new(SAMPLE_RATE, Channels::Mono).unwrap();
        let mut pcm = [0.0; FRAME];
        for p in packets {
            decoder.decode_float(&p, &mut pcm, false).unwrap();
            assert!(pcm.iter().all(|s| s.abs() < 1e-3));
        }
    }

    #[test]
    fn a_sound_arrives_at_its_own_pitch_and_level() {
        let mut uplink = beeping(30.0, "/440-100-beside");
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

    #[test]
    fn muting_silences_sounds() {
        let mut uplink = beeping(30.0, "/440-100-beside");
        uplink.configure(&with_beeper(30.0, true));
        let mut sent = 0;
        for _ in 0..20 {
            uplink.push(&[0.0; CHUNK], &mut |e| sent += i32::from(matches!(e, AudioEvent::Sounds { .. })));
        }
        assert_eq!(sent, 0);
    }
}
