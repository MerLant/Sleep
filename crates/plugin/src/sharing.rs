//! What sharing a screen takes besides capturing and encoding it, for plugins in
//! Rust: when to encode, at which size and with how many bits.

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::video::{Request, Share, Sink};

const MIN_BITRATE: u32 = 500_000;
/// A frame in motion gets few bits. Once the screen is still, the last one is
/// sent this many times more, and the encoder adds the missing detail.
const REFINEMENTS: u32 = 10;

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
    fn set_bitrate(&mut self, bitrate: u32);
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
    let pixels = u64::from(width) * u64::from(height) * u64::from(fps);
    // 0.06 bit per pixel: 7.5 Mbit/s at 1080p60, 30 Mbit/s at 4K60.
    (pixels * 6 / 100).clamp(1_000_000, 40_000_000) as u32
}

struct Control {
    stop: AtomicBool,
    keyframe: AtomicBool,
    /// What the network takes, bits per second.
    bitrate: AtomicU32,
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
    control: Arc<Control>,
    thread: Option<JoinHandle<()>>,
}

impl Encoding {
    /// `bitrate` is what the network takes at first. `open` is called for the first frame, and whenever their size changes.
    pub fn start<E: Encoder + 'static>(
        request: &Request,
        bitrate: u32,
        sink: Sink,
        open: impl Fn(EncoderConfig, OnPacket) -> Result<E, String> + Send + 'static,
    ) -> Result<(Self, Frames<E::Frame>), String> {
        let control = Arc::new(Control {
            stop: AtomicBool::new(false),
            keyframe: AtomicBool::new(true),
            bitrate: AtomicU32::new(bitrate),
        });
        let (tx, frames) = sync_channel(1);
        let (shared, request) = (control.clone(), request.clone());
        let thread = std::thread::Builder::new().name("video-encode".into()).spawn(move || {
            if let Err(e) = encode(&frames, &shared, &request, &sink, open) {
                sink.ended(&e);
            }
        });
        Ok((Self { capture: None, control, thread: Some(thread.map_err(|e| e.to_string())?) }, Frames(tx)))
    }

    /// Keeps the capture. It is dropped first, which has to stop it.
    pub fn fed_by(mut self, capture: impl Any + Send) -> Self {
        self.capture = Some(Box::new(capture));
        self
    }
}

impl Share for Encoding {
    fn set_bitrate(&mut self, bitrate: u32) {
        self.control.bitrate.store(bitrate, Ordering::Relaxed);
    }

    fn request_keyframe(&mut self) {
        self.control.keyframe.store(true, Ordering::Relaxed);
    }
}

impl Drop for Encoding {
    fn drop(&mut self) {
        drop(self.capture.take());
        self.control.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Returns when the capture is over, or if no encoder can be opened.
fn encode<E: Encoder>(
    frames: &Receiver<(E::Frame, (u32, u32))>,
    control: &Control,
    request: &Request,
    sink: &Sink,
    open: impl Fn(EncoderConfig, OnPacket) -> Result<E, String>,
) -> Result<(), String> {
    let start = Instant::now();
    let mut encoder: Option<(E, EncoderConfig, (u32, u32))> = None;
    // Kept so a viewer who joins while the screen is still gets a picture.
    let mut last = None;
    let mut refinements = 0;
    while !control.stop.load(Ordering::Relaxed) {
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

        let budget = |wanted| control.bitrate.load(Ordering::Relaxed).clamp(MIN_BITRATE, wanted);
        if encoder.as_ref().is_none_or(|(_, _, s)| s != size) {
            let (width, height) = fit(size.0, size.1, request.max_width, request.max_height);
            let wanted = suggested_bitrate(width, height, request.fps);
            let config = EncoderConfig { width, height, fps: request.fps, bitrate: budget(wanted) };
            // Two at once may be more than the hardware can take.
            drop(encoder.take());
            sink.format(width, height, wanted);
            let packets = sink.clone();
            let opened = open(config, Box::new(move |time, keyframe, data| packets.packet(time, keyframe, data)));
            encoder = Some((opened?, config, *size));
        }
        let Some((encoder, config, _)) = &mut encoder else { continue };

        let bitrate = budget(suggested_bitrate(config.width, config.height, config.fps));
        if bitrate.abs_diff(config.bitrate) > config.bitrate / 10 {
            config.bitrate = bitrate;
            encoder.set_bitrate(bitrate);
        }

        let keyframe = control.keyframe.swap(false, Ordering::Relaxed);
        if is_fresh || keyframe || refinements > 0 {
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
}
