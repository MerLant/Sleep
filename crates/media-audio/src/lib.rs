//! Voice pipeline: microphone → echo/noise suppression → Opus, and
//! Opus → jitter buffer → mix → speakers.
//!
//! Device callbacks only move samples through lock-free rings. All processing
//! happens on one worker thread, which owns every codec and buffer.

mod device;
mod dsp;
mod engine;
mod jitter;

pub use device::{input_devices, output_devices};
pub use engine::{AudioEngine, AudioEvent, Settings};

/// Everything between the device layer and the codec is 48 kHz mono.
pub const SAMPLE_RATE: u32 = 48_000;
/// 10 ms: the unit of RNNoise, the echo canceller and the mixer.
pub(crate) const CHUNK: usize = 480;
/// 20 ms: one Opus packet.
pub(crate) const FRAME: usize = 960;

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("audio device: {0}")]
    Device(#[from] cpal::Error),
    #[error("no {0} device")]
    NoDevice(&'static str),
    #[error("unsupported sample format {0}")]
    Format(cpal::SampleFormat),
    #[error("resampler: {0}")]
    Resampler(String),
    #[error("opus: {0}")]
    Opus(#[from] opus::Error),
}
