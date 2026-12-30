//! The one interface for everything that has to do with sound. A node takes sound at its
//! inputs and leaves sound at its outputs; whether that is the user's voice or somebody
//! else's is up to the user, who wires all nodes up as they like.
//!
//! The client's own nodes implement [`Node`]; so do those of plugins, which are
//! libraries that say what they have with [`export!`]. Plugins that show screens
//! are described in [`video`], and the sound of programs that goes with it in [`sound`]. What plugins draw in the window
//! is described in [`ui`].
//!
//! Only what both sides have to agree on belongs here: any change in this crate makes
//! all plugins that exist useless until they are rebuilt. What merely helps to write
//! one is in `sleep-plugin-kit`.

pub mod events;
pub mod export;
#[cfg(feature = "loader")]
pub mod loader;
pub mod sound;
pub mod ui;
pub mod video;

use std::any::Any;
use std::path::Path;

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
/// Of inputs, and of outputs.
pub const MAX_PORTS: usize = 8;

/// 10 ms of sound, nominally -1 to 1. Mono: a node for stereo has two inputs and two
/// outputs.
pub type Samples = [f32; CHUNK];

/// Names of [ports](Plugin::inputs). Every port carries one channel.
pub type Ports = &'static [&'static str];
pub const MONO: Ports = &["моно"];
pub const STEREO: Ports = &["Л", "П"];

/// What a node works on: 10 ms at each of its inputs and outputs.
pub struct Block<'a> {
    /// As many as [`Plugin::inputs`]. What several wires bring is added up; silence if
    /// there is none.
    pub inputs: &'a [Samples],
    /// As many as [`Plugin::outputs`]. Silent until the node writes to them.
    pub outputs: &'a mut [Samples],
    /// Probability that somebody speaks, 0 to 1.
    pub speech: f32,
}

impl Block<'_> {
    /// Copies the first input to the first output, for nodes that change it in place.
    pub fn through(&mut self) -> &mut Samples {
        self.outputs[0] = self.inputs[0];
        &mut self.outputs[0]
    }
}

pub enum Event {
    /// From the plugin's [`Ui`](ui::Ui), by [`Client::message`](ui::Client::message).
    Message(Box<dyn Any + Send>),
    /// Fall silent; also sent when the user mutes.
    Stop,
}

/// Handles the sound of one [`Source`]. Voices are not mixed before they get here: a node
/// that is wired to several people exists once for each of them. So signal state belongs
/// in the node, never in a `static`.
pub trait Node: Send {
    /// All parameter values in declared order. First called before `process`.
    fn configure(&mut self, _values: &[f32]) {}
    /// Runs on the audio thread, too.
    fn event(&mut self, _event: Event) {}
    /// Runs on the audio thread and must take far less than 10 ms. After an
    /// error the node is switched off.
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String>;
}

/// Whose sound a node gets. Most nodes do not care; a transcript does. Ids are those of
/// [`ui::Person`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// The user, and nodes without an input.
    Microphone,
    /// The voice of somebody else.
    Voice(i64),
    /// What somebody else plays beside their voice.
    Sounds(i64),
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

pub type Create = fn(&Path, Source) -> Result<Box<dyn Node>, String>;

/// A kind of node that a plugin offers; see [`export!`].
pub struct Plugin {
    /// Unique among all plugins; never changes. Lower-case Latin letters,
    /// digits, `_` and `-`.
    pub id: &'static str,
    pub name: &'static str,
    pub about: &'static str,
    /// Its inputs and outputs: [`MONO`], [`STEREO`], or names of your own, short ones, as
    /// the user reads them next to the wires. How many there are is all the client needs to
    /// know: with one of each, a node changes what goes through it; without an input it brings
    /// sound of its own; without an output it only listens, and cannot change anything.
    /// Up to [`MAX_PORTS`] each, and not none at all. While a node is off or loads, every input
    /// goes to the output with the same number.
    ///
    /// The user puts nodes where they want them. Only those without an input are wired up
    /// at once, to the room and to the speakers.
    pub inputs: Ports,
    pub outputs: Ports,
    pub params: &'static [Param],
    /// Gets the plugin's folder. Runs on a thread of its own, may be slow.
    pub create: Create,
}
