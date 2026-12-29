//! The one interface for everything that changes sound: between the microphone
//! and its encoder, and between a received voice and the speakers.
//!
//! The client's own nodes implement [`Node`]; so do those of plugins, which are
//! libraries that say what they have with [`export!`]. Plugins that show screens
//! are described in [`video`], what the user can set for that in [`panel`], and the
//! sound of programs that goes with it in [`sound`].

pub mod annexb;
pub mod clock;
pub mod events;
pub mod export;
pub mod filter;
#[cfg(feature = "loader")]
pub mod loader;
pub mod panel;
pub mod sharing;
pub mod sound;
pub mod video;

use std::path::{Path, PathBuf};

/// File name of the library in a plugin's folder.
pub const PLUGIN_FILE: &str = if cfg!(target_os = "macos") {
    "plugin.dylib"
} else if cfg!(windows) {
    "plugin.dll"
} else {
    "plugin.so"
};

pub const SAMPLE_RATE: u32 = 48_000;
/// Samples in a block: 10 ms.
pub const CHUNK: usize = 480;
pub const MAX_CHANNELS: usize = 2;

/// 10 ms of a track, the microphone or a received voice. Channels are kept
/// apart, not interleaved; beyond `channels` they mean nothing.
#[derive(Clone)]
pub struct Block {
    /// Changed in place, nominally -1 to 1.
    pub samples: [[f32; CHUNK]; MAX_CHANNELS],
    /// Sound for the others that is not the track itself, such as a clip: add to it,
    /// and set the sounds flag. It is sent beside the voice, no other node changes
    /// it, and every listener sets its volume apart. Microphone only.
    pub sounds: [[f32; CHUNK]; MAX_CHANNELS],
    /// Sound for the user's own speakers: add to it, and set the monitor flag.
    pub monitor: [[f32; CHUNK]; MAX_CHANNELS],
    /// 1 or 2, never more than the plugin's `max_channels`. Not for nodes to
    /// change.
    pub channels: u32,
    /// Probability that somebody speaks in this track, 0 to 1.
    pub speech: f32,
    /// Active, monitor, sounds. They matter for the microphone only; a received
    /// voice is just played.
    pub flags: u32,
}

impl Block {
    /// `samples` will be sent. The gate clears it while nobody speaks. A node
    /// that sets it where it was clear must overwrite `samples`: they still
    /// hold what the gate stopped.
    pub const ACTIVE: u32 = 1;
    /// `monitor` holds something.
    pub const MONITOR: u32 = 2;
    /// `sounds` holds something, and will be sent.
    pub const SOUNDS: u32 = 4;

    /// A block as it leaves a microphone.
    pub fn mono(samples: [f32; CHUNK], speech: f32) -> Self {
        let silence = [0.0; CHUNK];
        Self {
            samples: [samples, silence],
            sounds: [silence; 2],
            monitor: [silence; 2],
            channels: 1,
            speech,
            flags: Self::ACTIVE,
        }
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
    /// For nodes that bring [sounds](Block::sounds) of their own: neither the gate nor
    /// the order matters to them. They are offered for the microphone only, not for
    /// received voices.
    Beside,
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

/// A kind of node that a plugin offers; see [`export!`].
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
