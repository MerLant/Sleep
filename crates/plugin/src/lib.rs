//! The one interface for everything that changes sound: between the microphone
//! and its encoder, and between a received voice and the speakers.
//!
//! The client's own nodes implement [`Node`] directly. A plugin written in
//! Rust implements the same trait and calls [`export_plugins!`], which wraps
//! it in the C interface of [`raw`]. Plugins that capture the
//! screen are described in [`screen`], video codecs in [`codec`].

pub mod codec;
mod export;
pub mod filter;
pub mod host;
#[cfg(feature = "loader")]
pub mod loader;
pub mod raw;
pub mod screen;

use std::path::{Path, PathBuf};

pub const SAMPLE_RATE: u32 = 48_000;
/// Samples in a block: 10 ms.
pub const CHUNK: usize = 480;
pub const MAX_CHANNELS: usize = 2;

/// 10 ms of a track, the microphone or a received voice. Channels are kept
/// apart, not interleaved; beyond `channels` they mean nothing.
#[repr(C)]
#[derive(Clone)]
pub struct Block {
    /// Changed in place, nominally -1 to 1.
    pub samples: [[f32; CHUNK]; MAX_CHANNELS],
    /// Sound for the user's own speakers: add to it, and set the monitor flag.
    pub monitor: [[f32; CHUNK]; MAX_CHANNELS],
    /// 1 or 2, never more than the plugin's `max_channels`. Not for nodes to
    /// change.
    pub channels: u32,
    /// Probability that somebody speaks in this track, 0 to 1.
    pub speech: f32,
    /// Active, monitor, music. They matter for the microphone only; a received
    /// voice is just played.
    pub flags: u32,
}

impl Block {
    /// The block will be sent. The gate clears it while nobody speaks. A node
    /// that sets it where it was clear must overwrite `samples`: they still
    /// hold what the gate stopped.
    pub const ACTIVE: u32 = 1;
    /// `monitor` holds something.
    pub const MONITOR: u32 = 2;
    /// Encode as music rather than speech.
    pub const MUSIC: u32 = 4;

    /// A block as it leaves a microphone.
    pub fn mono(samples: [f32; CHUNK], speech: f32) -> Self {
        let silence = [0.0; CHUNK];
        Self { samples: [samples, silence], monitor: [silence; 2], channels: 1, speech, flags: Self::ACTIVE }
    }

    /// `samples` and `monitor` of every channel in use.
    pub fn channels(&mut self) -> impl Iterator<Item = (&mut [f32; CHUNK], &mut [f32; CHUNK])> {
        self.samples.iter_mut().zip(&mut self.monitor).take(self.channels as usize)
    }

    pub fn has(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }
}

pub enum Event {
    /// The user clicked one of the files kept for this node. Reading it takes
    /// longer than the audio thread may wait: do that on another thread.
    File(PathBuf),
    /// Fall silent; also sent when the user mutes.
    Stop,
}

/// Handles one track. Every track has a node of its own, and several may exist
/// at once: signal state belongs in the node, never in a `static`.
pub trait Node: Send {
    /// All parameter values in declared order. First called before `process`.
    fn configure(&mut self, _values: &[f32]) {}
    /// Runs on the audio thread, too.
    fn event(&mut self, _event: Event) {}
    /// Runs on the audio thread and must take far less than 10 ms. After an
    /// error the node is switched off.
    fn process(&mut self, block: &mut Block) -> Result<(), String>;
}

/// The kinds of sound that have a chain of nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track {
    /// The user's microphone, on its way to the others.
    Microphone,
    /// The others, on their way to the speakers. One list for all, but every
    /// voice has nodes of its own.
    Voices,
}

/// Where a node usually belongs. The user may still move it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Anywhere,
    BeforeGate,
    /// For nodes that bring sounds of their own. They are offered for the
    /// microphone only, not for received voices.
    AfterGate,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Control {
    /// The value is 0 or 1.
    Switch,
    Range {
        min: f32,
        max: f32,
        step: f32,
        unit: &'static str,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct Param {
    /// Identifies the value in settings; never changes.
    pub id: &'static str,
    pub name: &'static str,
    pub initial: f32,
    pub control: Control,
}

impl Param {
    /// Makes any stored value usable.
    pub fn repair(&self, value: Option<f32>) -> f32 {
        let value = value.filter(|v| v.is_finite()).unwrap_or(self.initial);
        match self.control {
            Control::Switch => f32::from(value != 0.0),
            Control::Range { min, max, .. } => value.max(min).min(max),
        }
    }
}

/// Files the user can add. The client keeps copies and shows a button for
/// each; a click sends [`Event::File`].
pub struct Files {
    /// File name extensions, such as "wav".
    pub types: &'static [&'static str],
    /// Says why a file is of no use. Runs on any thread, may be slow.
    pub check: fn(&Path) -> Result<(), String>,
}

/// What a plugin library offers; see [`export_plugins!`].
pub struct Plugin {
    /// Unique among all plugins; never changes. Lower-case Latin letters,
    /// digits, `_` and `-`.
    pub id: &'static str,
    pub name: &'static str,
    pub about: &'static str,
    pub place: Place,
    /// 1 or 2. The node is left out of tracks with more channels.
    pub max_channels: u32,
    /// Where the node runs as soon as the user allows the plugin.
    pub on_by_default: Option<Track>,
    pub params: &'static [Param],
    pub files: Option<Files>,
    /// Gets the plugin's folder. Runs on a thread of its own, may be slow.
    pub create: fn(&Path) -> Result<Box<dyn Node>, String>,
}

/// Exports a `&'static [Plugin]` from a `cdylib`.
#[macro_export]
macro_rules! export_plugins {
    ($plugins:expr) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn sleep_plugin_library() -> *const $crate::raw::Library {
            static LIBRARY: ::std::sync::OnceLock<&'static $crate::raw::Library> = ::std::sync::OnceLock::new();
            *LIBRARY.get_or_init(|| $crate::raw::export($plugins))
        }
    };
}

/// Transparent below 0.8, then bends smoothly towards 1.0, so several loud
/// sounds do not produce hard clipping.
pub fn soft_clip(x: f32) -> f32 {
    const KNEE: f32 = 0.8;
    let a = x.abs();
    if a <= KNEE {
        return x;
    }
    x.signum() * (KNEE + (1.0 - KNEE) * ((a - KNEE) / (1.0 - KNEE)).tanh())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_clip_is_transparent_then_bounded() {
        assert_eq!(soft_clip(0.5), 0.5);
        assert!(soft_clip(4.0) <= 1.0 && soft_clip(-4.0) >= -1.0);
        assert!(soft_clip(0.9) < soft_clip(1.2));
    }
}
