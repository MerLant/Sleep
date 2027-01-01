//! Runs nodes. Where sound comes from and where it goes is up to them, too: the microphone, the
//! speakers and both ends of the room are those of plugins. The nodes are the user's choice, see [`extensions`], and wired up as they like, all in
//! one [`graph`]; everything that is received has its own.
//!
//! All processing happens on one worker thread, once every 10 ms.

pub mod delay;
mod engine;
mod extension;
pub mod graph;
mod meter;
mod nodes;
mod pipeline;
mod readings;

pub use delay::Delay;
pub use engine::{AudioEngine, AudioEvent, Check, Manual, Player, Settings};
pub use extension::{CLARITY, Extension, RNNOISE, Values, add_nodes, extensions};
pub use graph::Track;
pub use meter::{Meters, NodeMeter, Timing};
pub use pipeline::Health;
pub use readings::{Lag, Readings, Way};
pub use sleep_plugin::sound::{Control, MONO, Param};

/// Everything here is at 48 kHz.
pub const SAMPLE_RATE: u32 = sleep_plugin::sound::SAMPLE_RATE;
/// 10 ms: the unit of all nodes.
pub(crate) const CHUNK: usize = sleep_plugin::sound::CHUNK;

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("audio thread: {0}")]
    Thread(std::io::Error),
}
