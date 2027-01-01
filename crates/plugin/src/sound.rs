//! Everything that has to do with sound. A node takes sound at its inputs and leaves
//! sound at its outputs; whether that is the user's voice or somebody else's is up to the
//! user, who wires all nodes up as they like.
//!
//! The client's own nodes implement [`Node`], too.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::Client;
use crate::events::{Events, Listener};

/// What a plugin can ask for: see [`Client::sound`].
pub struct Sound<'a>(pub(crate) &'a Client);

pub enum Action {
    Offer(&'static [Kind]),
    Configure { node: String, param: String, value: f32 },
    Watch(Events<Arc<Work>>),
}

impl Sound<'_> {
    /// Adds nodes to those the user can wire up. Offering one again changes nothing.
    pub fn offer(&self, nodes: &'static [Kind]) {
        self.0.ask(Action::Offer(nodes));
    }

    /// Changes a parameter of the plugin's own nodes of this kind. The new value comes back
    /// in [`State::nodes`](crate::state::State::nodes).
    pub fn configure(&self, node: impl Into<String>, param: impl Into<String>, value: f32) {
        self.0.ask(Action::Configure { node: node.into(), param: param.into(), value });
    }

    /// Tells what all nodes do, those of other plugins as well, every 10 ms while there is sound
    /// and until the [`Watching`] is dropped. All sound is copied for that, so do it only while it
    /// is of use. `tell` runs on the audio thread and must not block.
    pub fn watch(&self, mut tell: impl FnMut(Arc<Work>) + Send + 'static) -> Watching {
        // This is compiled into the plugin, and only there its panics can be caught.
        let listener = Listener::new(move |work| drop(catch_unwind(AssertUnwindSafe(|| tell(work)))));
        self.0.ask(Action::Watch(listener.events()));
        Watching(listener)
    }
}

/// See [`Sound::watch`].
#[must_use]
pub struct Watching(#[allow(dead_code)] Listener<Arc<Work>>);

/// What all nodes have done with 10 ms of sound.
#[derive(Debug)]
pub struct Work {
    /// Those who cannot be heard at the moment are missing.
    pub voices: Vec<Voice>,
}

/// One that is heard, with [nodes](Node) of its own.
#[derive(Debug)]
pub struct Voice {
    /// The same as long as it is there, and unlike all others.
    pub id: u64,
    pub source: Source,
    /// Otherwise it is something else that this person sends.
    pub speaks: bool,
    /// In the order in which they ran. Those that load or have failed are missing: they let the
    /// sound pass by.
    pub nodes: Vec<Ran>,
}

/// What a node has done.
#[derive(Debug)]
pub struct Ran {
    /// Its id in the graph, as in [`Wire`](crate::state::Wire).
    pub node: Arc<str>,
    pub took: Duration,
    pub inputs: Vec<Samples>,
    pub outputs: Vec<Samples>,
}

pub const SAMPLE_RATE: u32 = 48_000;
/// Samples in a block: 10 ms.
pub const CHUNK: usize = 480;
/// Of inputs, and of outputs.
pub const MAX_PORTS: usize = 8;

/// 10 ms of sound, nominally -1 to 1. Mono: a node for stereo has two inputs and two
/// outputs.
pub type Samples = [f32; CHUNK];

/// Names of [ports](Kind::inputs). Every port carries one channel.
pub type Ports = &'static [&'static str];
pub const MONO: Ports = &["моно"];
pub const STEREO: Ports = &["Л", "П"];
/// For where sound ends: what comes to the first one is heard on both sides.
pub const MONO_OR_STEREO: Ports = &["моно", "Л", "П"];

/// What a node works on: 10 ms at each of its inputs and outputs.
pub struct Block<'a> {
    /// As many as [`Kind::inputs`]. What several wires bring is added up; silence if
    /// there is none.
    pub inputs: &'a [Samples],
    /// As many as [`Kind::outputs`]. Silent until the node writes to them.
    pub outputs: &'a mut [Samples],
    /// How loud the user wants the [`Source`] to be, as a factor; 0 if they do not want to
    /// hear it at all. Only for nodes that play it: nobody else has to care.
    pub volume: f32,
    /// For the nodes at the ends of the room: what has come from the [`Source`], or what is to
    /// be sent. Everybody else finds nothing in here, and leaves nothing.
    pub packets: &'a mut Vec<Packet>,
}

/// Encoded sound on its way through the room. Nobody but the nodes at its ends looks into it.
#[derive(Debug, Clone)]
pub struct Packet {
    /// On a clock of 48 kHz.
    pub time: u64,
    pub data: Arc<[u8]>,
}

impl Block<'_> {
    /// Copies the first input to the first output, for nodes that change it in place.
    pub fn through(&mut self) -> &mut Samples {
        self.outputs[0] = self.inputs[0];
        &mut self.outputs[0]
    }
}

/// Handles the sound of one [`Source`]. Voices are not mixed before they get here: a node
/// that is wired to several people exists once for each of them. So signal state belongs
/// in the node, never in a `static`.
pub trait Node: Send {
    /// All parameter values in declared order. First called before `process`.
    fn configure(&mut self, _values: &[f32]) {}
    /// Runs on the audio thread and must take far less than 10 ms. After an
    /// error the node is switched off.
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String>;
}

/// Whose sound a node gets. Most nodes do not care; a transcript does. Ids are those of
/// [`Person`](crate::state::Person).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// The user, and nodes without an input.
    Microphone,
    /// Somebody else.
    Person(i64),
}

/// Two that are alike may seem to differ, but never the other way round.
#[allow(unpredictable_function_pointer_comparisons)]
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
    /// One of several things with names, which may come and go, such as devices. The value is
    /// what [`chosen`] makes of the name, or 0 for `none` of them.
    Choice {
        none: &'static str,
        /// Called whenever it is drawn, so it must be quick.
        names: fn() -> Vec<String>,
    },
}

/// The value of a [choice](Control::Choice). The same for the same name, always.
pub fn chosen(name: &str) -> f32 {
    let hash = name.bytes().fold(0x811c_9dc5_u32, |hash, b| (hash ^ u32::from(b)).wrapping_mul(0x0100_0193));
    // As many bits as an f32 keeps, and never 0.
    (hash >> 9 | 1 << 22) as f32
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
            Control::Choice { .. } => value,
        }
    }
}

pub type Create = fn(&Path, Source) -> Result<Box<dyn Node>, String>;

/// A kind of node that a plugin [offers](Sound::offer).
pub struct Kind {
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
    /// The user puts nodes where they want them. Only those without an input are in the graph
    /// at once, with an exit to the room of their own, and are heard by the user as well.
    pub inputs: Ports,
    pub outputs: Ports,
    pub params: &'static [Param],
    /// It brings what the computer plays anyway, to go with a picture: the user does not hear it
    /// twice, and of the others only those who watch hear it. Unless the user decides otherwise.
    pub recorded: bool,
    /// Gets the plugin's folder. Runs on a thread of its own, may be slow.
    pub create: Create,
}
