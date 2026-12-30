//! What encoding a captured screen takes besides the encoder: when to encode, at which size
//! and with how many bits.

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use sleep_plugin::stream::Needs;

use crate::capture::{Request, Sink};

const MIN_BITRATE: u32 = 500_000;
/// A frame in motion gets few bits. Once the screen is still, the last one is
/// sent this many times more, and the encoder adds the missing detail.
const REFINEMENTS: u32 = 10;
const MAX_BITRATE: u32 = 40_000_000;
/// The network never slows a stream down further than to this many frames per second.
const LOWEST_RATE: u32 = 15;
/// How long there have to be enough bits for more frames before they are sent.
/// Fewer are sent at once.
const PATIENCE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    /// Of the stream. Frames of another size are to be scaled.
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Bits per second.
    pub bitrate: u32,
}

/// Takes the time, whether it is a keyframe, and an access unit in Annex B. Called
/// from any thread, in the order of the frames.
pub type OnPacket = Box<dyn Fn(u64, bool, &[u8]) + Send + Sync>;

/// Opened and used on one thread.
pub trait Encoder {
    /// Clones share the picture.
    type Frame: Clone + Send + 'static;
    /// `time` is on a 90 kHz clock. The first packet is always a keyframe.
    fn encode(&mut self, frame: &Self::Frame, time: u64, keyframe: bool) -> Result<(), String>;
    /// The network takes `bitrate` now, and `fps` frames per second will come at most:
    /// they should share all of the bits.
    fn set_rate(&mut self, bitrate: u32, fps: u32);
}

/// Fits `width`×`height` into the limits, keeping the aspect ratio. H.264
/// 4:2:0 needs even sizes.
pub fn fit(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let scale =
        (f64::from(max_width) / f64::from(width.max(1))).min(f64::from(max_height) / f64::from(height.max(1))).min(1.0);
    let even = |v: u32| (((f64::from(v) * scale) / 2.0).round() as u32 * 2).max(2);
    (even(width), even(height))
}

/// Bits per second that keep screen text readable at this size and rate.
pub fn suggested_bitrate(width: u32, height: u32, fps: u32) -> u32 {
    // 7.5 Mbit/s at 1080p60, 30 Mbit/s at 4K60.
    ideal_bitrate(width, height, fps).clamp(1_000_000, MAX_BITRATE.into()) as u32
}

/// As few bits per second as a stream may be brought down to for the sake of slow
/// viewers: enough for the lowest frame rate.
fn least_bitrate(width: u32, height: u32, fps: u32) -> u32 {
    suggested_bitrate(width, height, fps.min(LOWEST_RATE))
}

/// What a stream of this size should be given.
fn needs(request: &Request, (width, height): (u32, u32)) -> Needs {
    let most = suggested_bitrate(width, height, request.fps);
    let least = if request.adaptive { least_bitrate(width, height, request.fps).min(most) } else { most };
    Needs { most, least }
}

/// 0.06 bit per pixel.
fn ideal_bitrate(width: u32, height: u32, fps: u32) -> u64 {
    u64::from(width) * u64::from(height) * u64::from(fps) * 6 / 100
}

/// Sends fewer frames when there are not enough bits for all of them: a few sharp ones
/// are better than many that nobody can read.
struct Pace {
    /// What the user has chosen.
    full: u32,
    adaptive: bool,
    /// What is sent now: every frame, every second one, every third one…, so that they
    /// stay evenly spaced.
    fps: u32,
    /// Since when there have been enough bits for more.
    better: Option<Instant>,
    /// When the next frame is due.
    next: Option<Instant>,
}

impl Pace {
    fn new(request: &Request) -> Self {
        Self { full: request.fps, adaptive: request.adaptive, fps: request.fps, better: None, next: None }
    }

    /// The most frames per second that still look good with so many bits.
    fn affordable(&self, (width, height): (u32, u32), bitrate: u32) -> u32 {
        // Somewhat blurred is fine. The limit is for rates that would need more than is ever sent.
        let enough = |fps| (ideal_bitrate(width, height, fps) * 6 / 10).min(u64::from(MAX_BITRATE / 2));
        let mut lowest = self.full;
        for fps in (1..).map(|n| self.full / n).take_while(|fps| *fps >= LOWEST_RATE) {
            if u64::from(bitrate) >= enough(fps) {
                return fps;
            }
            lowest = fps;
        }
        lowest
    }

    fn adapt(&mut self, now: Instant, size: (u32, u32), bitrate: u32) {
        if !self.adaptive {
            return;
        }
        let (most, safe) = (self.affordable(size, bitrate), self.affordable(size, bitrate / 6 * 5));
        if most < self.fps {
            (self.fps, self.better) = (most, None);
        } else if safe <= self.fps {
            self.better = None;
        } else if now.duration_since(*self.better.get_or_insert(now)) >= PATIENCE {
            (self.fps, self.better) = (safe, None);
        }
    }

    /// Whether a frame that has been captured now is to be sent.
    fn takes(&mut self, now: Instant) -> bool {
        if self.fps >= self.full {
            self.next = None;
            return true;
        }
        // Captured frames come a little early or late.
        let slack = Duration::from_secs(1) / self.full / 2;
        let next = self.next.unwrap_or(now);
        if now + slack < next {
            return false;
        }
        let from = if now > next + slack { now } else { next };
        self.next = Some(from + Duration::from_secs(1) / self.fps);
        true
    }
}

/// Takes captured frames with their size.
pub struct Frames<F>(SyncSender<(F, (u32, u32))>);

impl<F> Clone for Frames<F> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<F> Frames<F> {
    /// Returns at once: a busy encoder skips frames, never lags. Do not repeat a
    /// picture that has not changed.
    pub fn send(&self, frame: F, size: (u32, u32)) {
        let _ = self.0.try_send((frame, size));
    }
}

/// Encodes captured frames on a thread of its own, until it is dropped.
pub struct Encoding {
    capture: Option<Box<dyn Any + Send>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Encoding {
    /// `open` is called for the first frame, and whenever their size changes.
    pub fn start<E: Encoder + 'static>(
        request: &Request,
        sink: Sink,
        open: impl Fn(EncoderConfig, OnPacket) -> Result<E, String> + Send + 'static,
    ) -> Result<(Self, Frames<E::Frame>), String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, frames) = sync_channel(1);
        let (shared, request) = (stop.clone(), request.clone());
        let thread = std::thread::Builder::new().name("video-encode".into()).spawn(move || {
            if let Err(e) = encode(&frames, &shared, &request, &sink, open) {
                sink.ended(&e);
            }
        });
        Ok((Self { capture: None, stop, thread: Some(thread.map_err(|e| e.to_string())?) }, Frames(tx)))
    }

    /// Keeps the capture. It is dropped first, which has to stop it.
    pub fn fed_by(mut self, capture: impl Any + Send) -> Self {
        self.capture = Some(Box::new(capture));
        self
    }
}

impl Drop for Encoding {
    fn drop(&mut self) {
        drop(self.capture.take());
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Returns when the capture is over, or if no encoder can be opened.
fn encode<E: Encoder>(
    frames: &Receiver<(E::Frame, (u32, u32))>,
    stop: &AtomicBool,
    request: &Request,
    sink: &Sink,
    open: impl Fn(EncoderConfig, OnPacket) -> Result<E, String>,
) -> Result<(), String> {
    let start = Instant::now();
    let mut encoder: Option<(E, EncoderConfig, (u32, u32))> = None;
    // Kept so a viewer who joins while the screen is still gets a picture.
    let mut last = None;
    let mut refinements = 0;
    let mut pace = Pace::new(request);
    // What the encoder counts on.
    let mut told = request.fps;
    while !stop.load(Ordering::Relaxed) {
        let fresh = match frames.recv_timeout(Duration::from_millis(50)) {
            Ok(frame) => Some(frame),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if fresh.is_some() {
            refinements = REFINEMENTS;
        }
        let is_fresh = fresh.is_some();
        last = fresh.or(last);
        let Some((frame, size)) = &last else { continue };

        let budget = |wanted| sink.bitrate().clamp(MIN_BITRATE, wanted);
        if encoder.as_ref().is_none_or(|(_, _, s)| s != size) {
            let (width, height) = fit(size.0, size.1, request.max_width, request.max_height);
            let wanted = suggested_bitrate(width, height, request.fps);
            let config = EncoderConfig { width, height, fps: request.fps, bitrate: budget(wanted) };
            // Two at once may be more than the hardware can take.
            drop(encoder.take());
            sink.needs(needs(request, (width, height)));
            let packets = sink.clone();
            let opened = open(config, Box::new(move |time, _, data| packets.packet(time, data)));
            encoder = Some((opened?, config, *size));
            told = config.fps;
        }
        let Some((encoder, config, _)) = &mut encoder else { continue };

        let bitrate = budget(suggested_bitrate(config.width, config.height, config.fps));
        let now = Instant::now();
        pace.adapt(now, (config.width, config.height), bitrate);
        if pace.fps != told || bitrate.abs_diff(config.bitrate) > config.bitrate / 10 {
            (config.bitrate, told) = (bitrate, pace.fps);
            encoder.set_rate(bitrate, told);
        }

        let keyframe = sink.wants_keyframe();
        // If the last one before the picture stands still is skipped, a refinement shows it.
        let due = if is_fresh { pace.takes(now) } else { refinements > 0 };
        if due || keyframe {
            refinements -= u32::from(!is_fresh && refinements > 0);
            let time = start.elapsed().as_micros() as u64 * 9 / 100;
            if let Err(e) = encoder.encode(frame, time, keyframe) {
                eprintln!("video encode: {e}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_aspect_and_evenness() {
        assert_eq!(fit(3024, 1964, 1920, 1080), (1662, 1080));
        assert_eq!(fit(1280, 720, 1920, 1080), (1280, 720));
        assert_eq!(fit(1281, 721, 1920, 1080), (1282, 722));
    }

    const HD: (u32, u32) = (1920, 1080);

    fn pace(fps: u32, adaptive: bool) -> Pace {
        let source = String::new();
        let (max_width, max_height) = HD;
        Pace::new(&Request { source, max_width, max_height, fps, adaptive, options: Default::default() })
    }

    #[test]
    fn slow_viewers_do_not_bring_it_down_to_nothing() {
        let needs = |adaptive| {
            let (source, options) = (String::new(), Default::default());
            super::needs(&Request { source, max_width: 1920, max_height: 1080, fps: 60, adaptive, options }, HD)
        };
        assert_eq!(needs(true), Needs { most: 7_464_960, least: 1_866_240 });
        assert_eq!(needs(false).least, needs(false).most);
    }

    #[test]
    fn fewer_bits_mean_fewer_frames() {
        let rates = |fps, size| [8, 4, 2, 1].map(|m| pace(fps, true).affordable(size, m * 1_000_000));
        assert_eq!(rates(60, HD), [60, 30, 20, 15]);
        assert_eq!(rates(30, HD), [30, 30, 15, 15]);
        // Small pictures need little, and what is slow already stays as it is.
        assert_eq!(rates(60, (640, 360)), [60; 4]);
        assert_eq!(rates(10, HD), [10; 4]);
        // Whatever is chosen can be reached.
        assert_eq!(pace(240, true).affordable((3840, 2160), MAX_BITRATE / 6 * 5), 240);
    }

    #[test]
    fn the_rate_falls_at_once_and_rises_later() {
        let (mut pace, start) = (pace(60, true), Instant::now());
        let mut at = |ms, megabits: u32| {
            pace.adapt(start + Duration::from_millis(ms), HD, megabits * 1_000_000);
            pace.fps
        };
        assert_eq!([at(0, 8), at(10, 2), at(20, 8), at(1900, 8)], [60, 20, 20, 20]);
        // A short drop starts the wait anew.
        assert_eq!([at(1950, 2), at(2100, 8), at(4000, 8), at(4100, 8)], [20, 20, 20, 60]);

        let mut fixed = self::pace(60, false);
        fixed.adapt(start, HD, 500_000);
        assert_eq!(fixed.fps, 60);
    }

    #[test]
    fn skipped_frames_leave_even_gaps() {
        let start = Instant::now();
        for (fps, every) in [(60, 1), (30, 2), (20, 3), (15, 4)] {
            let mut pace = pace(60, true);
            pace.fps = fps;
            // They come up to 5 ms late.
            let at = |n: u64| start + Duration::from_micros(n * 16_667 + n * 7 % 6 * 1000);
            let sent: Vec<_> = (0..120).filter(|n| pace.takes(at(*n))).collect();
            assert_eq!(sent, (0..120).step_by(every).collect::<Vec<_>>(), "{fps}");
            // Then the picture moves again after a while.
            let later = start + Duration::from_secs(9);
            assert!(pace.takes(later));
            assert_eq!(pace.takes(later + Duration::from_millis(16)), fps == 60);
        }
    }
}
