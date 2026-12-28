use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use tracing::{debug, error, warn};

use crate::device::{Input, Output, open_input, open_output};
use crate::dsp::{Denoiser, EchoCanceller, Gate, Resampler, soft_clip};
use crate::jitter::{JitterBuffer, Playout};
use crate::{AudioError, CHUNK, FRAME, SAMPLE_RATE};

const TICK: Duration = Duration::from_millis(5);
const REOPEN_AFTER: Duration = Duration::from_secs(1);
/// Transparent for speech at 48 kHz mono.
const VOICE_BITRATE: i32 = 48_000;
/// Longest Opus packet: 120 ms.
const MAX_DECODED: usize = 5760;

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub input: Option<String>,
    pub output: Option<String>,
    pub noise_suppression: bool,
    pub muted: bool,
    pub deafened: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { input: None, output: None, noise_suppression: true, muted: false, deafened: false }
    }
}

#[derive(Debug, Clone)]
pub enum AudioEvent {
    /// An Opus packet to send; `time` is on the 48 kHz media clock.
    Packet { time: u64, data: Arc<[u8]> },
    /// `None` is the local user.
    Speaking { source: Option<i64>, speaking: bool },
    /// The device could not be opened; the engine keeps retrying.
    DeviceError(String),
}

enum Control {
    Settings(Settings),
    Packet { source: i64, time: u64, data: Arc<[u8]> },
    Gain { source: i64, gain: f32 },
    Remove(i64),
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
        let encoder = Uplink::new()?;
        let (control, inbox) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || Worker::new(settings, encoder, Box::new(on_event)).run(&inbox))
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

    pub fn set_gain(&self, source: i64, gain: f32) {
        let _ = self.control.send(Control::Gain { source, gain });
    }

    pub fn remove(&self, source: i64) {
        let _ = self.control.send(Control::Remove(source));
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

/// Microphone samples in, Opus packets out.
struct Uplink {
    encoder: Encoder,
    denoiser: Denoiser,
    gate: Gate,
    frame: Vec<f32>,
    /// Whether any chunk of the current frame passed the gate.
    open: bool,
    time: u64,
    was_open: bool,
}

impl Uplink {
    fn new() -> Result<Self, AudioError> {
        let mut encoder = Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Voip)?;
        encoder.set_bitrate(Bitrate::Bits(VOICE_BITRATE))?;
        encoder.set_signal(Signal::Voice)?;
        // In-band FEC lets the receiver rebuild a lost packet from the next.
        encoder.set_inband_fec(true)?;
        encoder.set_packet_loss_perc(5)?;
        Ok(Self {
            encoder,
            denoiser: Denoiser::new(),
            gate: Gate::default(),
            frame: Vec::with_capacity(FRAME),
            open: false,
            time: 0,
            was_open: false,
        })
    }

    /// Processes one 10 ms chunk; every second call may emit a packet.
    fn push(&mut self, chunk: &mut [f32], settings: &Settings, emit: &mut dyn FnMut(AudioEvent)) {
        let speech = self.denoiser.process(chunk, settings.noise_suppression);
        self.open |= self.gate.update(speech) && !settings.muted;
        self.frame.extend_from_slice(chunk);
        if self.frame.len() < FRAME {
            return;
        }
        if self.open != self.was_open {
            self.was_open = self.open;
            emit(AudioEvent::Speaking { source: None, speaking: self.open });
        }
        if self.open {
            match self.encoder.encode_vec_float(&self.frame, 1275) {
                Ok(data) => emit(AudioEvent::Packet { time: self.time, data: data.into() }),
                Err(e) => warn!("opus encode: {e}"),
            }
        }
        // The clock runs through silence, so receivers see pauses as pauses.
        self.time += FRAME as u64;
        self.frame.clear();
        self.open = false;
    }
}

/// One remote speaker.
struct Voice {
    jitter: JitterBuffer,
    decoder: Decoder,
    pcm: Vec<f32>,
    gain: f32,
    speaking: bool,
}

impl Voice {
    fn new() -> Result<Self, AudioError> {
        Ok(Self {
            jitter: JitterBuffer::default(),
            decoder: Decoder::new(SAMPLE_RATE, Channels::Mono)?,
            pcm: vec![],
            gain: 1.0,
            speaking: false,
        })
    }

    /// Adds the next 10 ms to `mix`; returns true if `speaking` changed.
    fn mix_into(&mut self, mix: &mut [f32; CHUNK]) -> bool {
        let mut changed = false;
        if self.pcm.len() < CHUNK {
            let mut buf = [0.0f32; MAX_DECODED];
            let playout = self.jitter.pop();
            let speaking = playout != Playout::Silence;
            changed = speaking != self.speaking;
            self.speaking = speaking;
            let decoded = match playout {
                Playout::Packet(data) => self.decoder.decode_float(&data, &mut buf, false),
                Playout::Lost(Some(next)) => self.decoder.decode_float(&next, &mut buf[..FRAME], true),
                // Empty input asks the decoder for packet loss concealment.
                Playout::Lost(None) => self.decoder.decode_float(&[], &mut buf[..FRAME], false),
                Playout::Silence => Ok(FRAME),
            };
            match decoded {
                Ok(n) => self.pcm.extend_from_slice(&buf[..n]),
                Err(e) => {
                    debug!("opus decode: {e}");
                    self.pcm.resize(self.pcm.len() + FRAME, 0.0);
                }
            }
        }
        for (m, s) in mix.iter_mut().zip(self.pcm.drain(..CHUNK)) {
            *m += s * self.gain;
        }
        changed
    }
}

type OpenedInput = Result<(Input, Resampler), AudioError>;

struct Devices {
    input: Option<(Input, Resampler)>,
    /// Opening a microphone blocks while the system asks for permission, so
    /// it happens on a thread of its own and arrives here.
    opening: Option<mpsc::Receiver<OpenedInput>>,
    output: Option<(Output, Resampler)>,
    failed: Arc<AtomicBool>,
}

struct Worker {
    settings: Settings,
    emit: Box<dyn FnMut(AudioEvent) + Send>,
    uplink: Uplink,
    voices: HashMap<i64, Voice>,
    gains: HashMap<i64, f32>,
    echo: EchoCanceller,
    captured: Vec<f32>,
    rendered: Vec<f32>,
}

impl Worker {
    fn new(settings: Settings, uplink: Uplink, emit: Box<dyn FnMut(AudioEvent) + Send>) -> Self {
        Self {
            settings,
            emit,
            uplink,
            voices: HashMap::new(),
            gains: HashMap::new(),
            echo: EchoCanceller::new(),
            captured: vec![],
            rendered: vec![],
        }
    }

    fn open(&mut self) -> Devices {
        let failed = Arc::new(AtomicBool::new(false));
        // Speakers first: a pending microphone prompt can hold up later calls.
        let output = open_output(self.settings.output.as_deref(), failed.clone())
            .and_then(|o| Ok((Resampler::new(SAMPLE_RATE, o.rate)?, o)))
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
            if let Some((output, resampler)) = &mut devices.output {
                self.render(output, resampler);
            }
        }
    }

    /// Returns true when the devices must be reopened.
    fn control(&mut self, control: Control) -> bool {
        match control {
            Control::Settings(new) => {
                let reopen = new.input != self.settings.input || new.output != self.settings.output;
                self.settings = new;
                return reopen;
            }
            Control::Packet { source, time, data } => {
                if let Some(v) = self.voices.get_mut(&source) {
                    v.jitter.push(time, data);
                } else if let Ok(mut v) = Voice::new() {
                    v.gain = self.gains.get(&source).copied().unwrap_or(1.0);
                    v.jitter.push(time, data);
                    self.voices.insert(source, v);
                }
            }
            Control::Gain { source, gain } => {
                self.gains.insert(source, gain);
                if let Some(v) = self.voices.get_mut(&source) {
                    v.gain = gain;
                }
            }
            Control::Remove(source) => {
                self.voices.remove(&source);
            }
            Control::Stop => {}
        }
        false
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
            self.uplink.push(chunk, &self.settings, &mut self.emit);
        }
        self.captured.drain(..whole);
    }

    fn render(&mut self, output: &mut Output, resampler: &mut Resampler) {
        // Keep two device blocks (at least 20 ms) queued: one being played and
        // one to survive a late wakeup of this thread.
        let block = output.block.load(Ordering::Relaxed);
        let target = (2 * block).max(output.rate as usize / 50);
        let capacity = output.ring.buffer().capacity();
        while capacity - output.ring.slots() < target.min(capacity / 2) {
            let mut mix = [0.0f32; CHUNK];
            for (source, voice) in &mut self.voices {
                if voice.mix_into(&mut mix) {
                    (self.emit)(AudioEvent::Speaking { source: Some(*source), speaking: voice.speaking });
                }
            }
            if self.settings.deafened {
                mix.fill(0.0);
            }
            mix.iter_mut().for_each(|s| *s = soft_clip(*s));
            self.echo.played(&mix);
            self.rendered.clear();
            if let Err(e) = resampler.process(&mix, &mut self.rendered) {
                warn!("{e}");
                return;
            }
            for s in &self.rendered {
                let _ = output.ring.push(*s);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encoder → lossy "network" → jitter buffer → decoder, without devices.
    #[test]
    fn speech_path_survives_loss() {
        let settings = Settings { noise_suppression: false, ..Settings::default() };
        let mut uplink = Uplink::new().unwrap();
        let mut packets = vec![];
        for i in 0..200u32 {
            let mut chunk: Vec<f32> = (0..CHUNK as u32)
                .map(|n| ((i * CHUNK as u32 + n) as f32 * 300.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.3)
                .collect();
            uplink.gate.hold = 10; // a sine is not speech; force the gate open
            uplink.push(&mut chunk, &settings, &mut |e| {
                if let AudioEvent::Packet { time, data } = e {
                    packets.push((time, data));
                }
            });
        }
        assert_eq!(packets.len(), 100);
        assert!(packets.windows(2).all(|w| w[1].0 - w[0].0 == FRAME as u64));

        let mut voice = Voice::new().unwrap();
        let mut energy = vec![];
        for (i, (time, data)) in packets.into_iter().enumerate() {
            if i % 10 != 5 {
                voice.jitter.push(time, data);
            }
            for _ in 0..2 {
                let mut mix = [0.0; CHUNK];
                voice.mix_into(&mut mix);
                energy.push((mix.iter().map(|s| s * s).sum::<f32>() / CHUNK as f32).sqrt());
            }
        }
        assert!(voice.speaking);
        // RMS of a 0.3 sine is 0.21. A pure tone dips while the decoder re-locks
        // its phase after a loss, so check the average, not each chunk.
        let mean = energy[4..].iter().sum::<f32>() / (energy.len() - 4) as f32;
        assert!(mean > 0.15, "too quiet: {mean}");
    }

    #[test]
    fn muting_stops_packets_but_not_the_clock() {
        let mut uplink = Uplink::new().unwrap();
        let mut sent = 0;
        let muted = Settings { muted: true, ..Settings::default() };
        for _ in 0..20 {
            uplink.gate.hold = 10;
            uplink.push(&mut [0.1; CHUNK], &muted, &mut |e| sent += i32::from(matches!(e, AudioEvent::Packet { .. })));
        }
        assert_eq!(sent, 0);
        assert_eq!(uplink.time, 10 * FRAME as u64);
    }
}
