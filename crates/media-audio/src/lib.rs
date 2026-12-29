//! Voice pipeline: microphone → echo cancellation → nodes → Opus, and
//! Opus → jitter buffer → nodes → mix → speakers. The nodes are the user's
//! choice, see [`extensions`]; every received voice has its own.
//!
//! Clips that nodes put beside the microphone are a track of their own, so that
//! every listener can set their volume apart from the voice.
//!
//! The sound of a shared screen goes its own way, in stereo and without nodes: it
//! is encoded by [`ScreenEncoder`], and joins the voices in the mix.
//!
//! Device callbacks only move samples through lock-free rings. All processing
//! happens on one worker thread, which owns every codec and buffer.

mod device;
mod dsp;
mod engine;
mod extension;
mod jitter;
mod nodes;
mod pipeline;
mod plugin;
mod screen;
#[cfg(test)]
mod testing;

pub use device::{input_devices, output_devices};
pub use engine::{AudioEngine, AudioEvent, Gains, Player, Settings};
pub use extension::{Active, CLARITY, Extension, GATE, RNNOISE, Values, add_nodes, extensions};
pub use screen::ScreenEncoder;
pub use sleep_plugin::{Control, Param, Place, Track};

/// Everything between the device layer and the codec is at 48 kHz.
pub const SAMPLE_RATE: u32 = sleep_plugin::SAMPLE_RATE;
/// 10 ms: the unit of RNNoise, the echo canceller and the mixer.
pub(crate) const CHUNK: usize = sleep_plugin::CHUNK;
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
