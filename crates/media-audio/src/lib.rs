//! Runs nodes, and knows nothing of sound itself: all nodes are those of plugins, see
//! [`extensions`], also the microphone, the speakers and both ends of the room. The user wires them
//! up as they like, all in one [`graph`]; everything that is received has its own.
//!
//! All processing happens on one worker thread, once every 10 ms.

mod engine;
mod extension;
pub mod graph;
mod pipeline;

pub use engine::{AudioEngine, AudioEvent, Check, Manual, Player, Settings};
pub use extension::{Extension, Values, add_nodes, extensions};
pub use graph::Track;
pub use pipeline::Health;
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
