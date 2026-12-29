use std::sync::Arc;
use std::time::{Duration, Instant};

use opus::{Application, Bitrate, Channels, Encoder, Signal};
use tracing::warn;

use crate::{AudioError, FRAME, SAMPLE_RATE};

/// Encodes the sound of a shared screen: music, films and games rather than
/// speech, hence stereo and more bits.
pub struct ScreenEncoder {
    encoder: Encoder,
    /// Left and right in turn, less than a packet.
    frame: Vec<f32>,
    time: u64,
    /// When samples came last.
    last: Option<Instant>,
    /// Packets since the last sound.
    quiet: u32,
}

impl ScreenEncoder {
    /// Bits per second. Transparent for nearly everything in stereo.
    pub const BITRATE: u32 = 128_000;
    /// Systems stop to deliver samples while nothing sounds. The receiver takes a
    /// hole of this size for a pause, not for a loss.
    const PAUSE: Duration = Duration::from_millis(200);
    /// Silence that is still sent, so that the end of a sound is not guessed: 200 ms.
    const TAIL: u32 = 10;

    pub fn new() -> Result<Self, AudioError> {
        let mut encoder = Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::Audio)?;
        encoder.set_bitrate(Bitrate::Bits(Self::BITRATE as i32))?;
        encoder.set_signal(Signal::Music)?;
        Ok(Self { encoder, frame: Vec::with_capacity(2 * FRAME), time: 0, last: None, quiet: Self::TAIL })
    }

    /// Takes any number of samples, left and right in turn, that were captured just
    /// before `now`. `emit` gets Opus packets with their time on the 48 kHz media
    /// clock.
    pub fn push(&mut self, mut samples: &[f32], now: Instant, mut emit: impl FnMut(u64, Arc<[u8]>)) {
        let pause = self.last.replace(now).map_or(Duration::ZERO, |last| now - last);
        if pause >= Self::PAUSE {
            self.frame.clear();
            self.time += (pause.as_millis() as u64 / 20 + 1) * FRAME as u64;
        }
        while !samples.is_empty() {
            let (part, rest) = samples.split_at(samples.len().min(2 * FRAME - self.frame.len()));
            self.frame.extend_from_slice(part);
            samples = rest;
            if self.frame.len() < 2 * FRAME {
                return;
            }
            self.quiet = if self.frame.iter().any(|s| *s != 0.0) { 0 } else { self.quiet.saturating_add(1) };
            if self.quiet <= Self::TAIL {
                match self.encoder.encode_vec_float(&self.frame, 1275) {
                    Ok(data) => emit(self.time, data.into()),
                    Err(e) => warn!("opus encode: {e}"),
                }
            }
            self.time += FRAME as u64;
            self.frame.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_are_not_sent_but_keep_the_time() {
        let mut encoder = ScreenEncoder::new().unwrap();
        let start = Instant::now();
        let mut times = |sample, at| {
            let mut times = vec![];
            encoder.push(&[sample; 2 * 20 * FRAME], start + Duration::from_millis(at), |time, _| {
                times.push(time / FRAME as u64);
            });
            times
        };
        // Nothing has sounded yet.
        assert!(times(0.0, 0).is_empty());
        assert_eq!(times(0.1, 20), (20..40).collect::<Vec<_>>());
        assert_eq!(times(0.0, 40), (40..50).collect::<Vec<_>>());
        // The system was silent for a second.
        assert_eq!(times(0.1, 1040)[0], 60 + 51);
    }
}
