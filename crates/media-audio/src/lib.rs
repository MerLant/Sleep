//! Voice pipeline: nodes → Opus, and Opus → jitter buffer → nodes. Where sound comes from and
//! where it is heard is up to nodes, too: the microphone and the speakers are those of a
//! plugin. The nodes are the user's choice, see [`extensions`], and wired up as they like, all in
//! one [`graph`]; everything that is received has its own.
//!
//! All processing happens on one worker thread, which owns every codec and buffer, once
//! every 10 ms.

pub mod delay;
mod engine;
mod extension;
pub mod graph;
mod jitter;
mod meter;
mod nodes;
mod pipeline;
mod readings;
mod stream;

pub use delay::Delay;
pub use engine::{AudioEngine, AudioEvent, BITRATE, Check, Manual, Player, Settings};
pub use extension::{CLARITY, Extension, ONLY_SPEECH, RNNOISE, Values, add_nodes, extensions};
pub use graph::Track;
pub use meter::{Meters, NodeMeter, Timing};
pub use pipeline::Health;
pub use readings::{Lag, Readings, Way};
pub use sleep_plugin::sound::{Control, MONO, Param};
pub use stream::StreamEncoder;

/// Everything between the device layer and the codec is at 48 kHz.
pub const SAMPLE_RATE: u32 = sleep_plugin::sound::SAMPLE_RATE;
/// 10 ms: the unit of all nodes.
pub(crate) const CHUNK: usize = sleep_plugin::sound::CHUNK;
/// 20 ms: one Opus packet.
pub(crate) const FRAME: usize = 960;

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("audio thread: {0}")]
    Thread(std::io::Error),
    #[error("opus: {0}")]
    Opus(#[from] opus::Error),
}
