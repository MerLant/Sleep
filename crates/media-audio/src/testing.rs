//! Nodes for tests, installed through the plugin interface.

use std::path::Path;
use std::sync::{Mutex, Once};

use sleep_plugin::export::Exports;
use sleep_plugin::{Block, Control, Event, MONO, Node, Param, Plugin, Samples, Source, loader};

use crate::CHUNK;
use crate::extension::add_nodes;
use crate::graph::Slot;

/// Plays tones, and has no input.
pub const BEEPER: &str = "beeper";
/// Adds twice its second input to its first one.
pub const MIXER: &str = "mixer";
/// Has no output, see [`HEARD`].
pub const LISTENER: &str = "listener";

/// A message is a text like `440-50`: 50 blocks of a 440 Hz tone. 0 Hz gives a
/// constant signal.
#[derive(Default)]
struct Beeper {
    hz: f32,
    left: usize,
    phase: usize,
    level: f32,
}

impl Node for Beeper {
    fn configure(&mut self, values: &[f32]) {
        self.level = values[0] / 100.0;
    }

    fn event(&mut self, event: Event) {
        self.left = 0;
        if let Event::Message(message) = event {
            let name = *message.downcast::<&str>().unwrap();
            let (hz, blocks) = name.split_once('-').unwrap();
            (self.hz, self.left, self.phase) = (hz.parse().unwrap(), blocks.parse().unwrap(), 0);
        }
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        if self.left == 0 {
            return Ok(());
        }
        self.left -= 1;
        for (n, s) in block.outputs[0].iter_mut().enumerate() {
            let turn = (self.phase + n) as f32 * self.hz / 48_000.0 * std::f32::consts::TAU;
            *s = if self.hz == 0.0 { self.level } else { turn.sin() * self.level };
        }
        self.phase += CHUNK;
        Ok(())
    }
}

struct Mixer;

impl Node for Mixer {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let side = block.inputs[1];
        block.through().iter_mut().zip(side).for_each(|(s, o)| *s += 2.0 * o);
        Ok(())
    }
}

/// The first sample of what every listener has heard last.
pub static HEARD: Mutex<Vec<(Source, f32)>> = Mutex::new(vec![]);

struct Listener(Source);

impl Node for Listener {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let mut heard = HEARD.lock().unwrap();
        heard.retain(|(source, _)| *source != self.0);
        heard.push((self.0, block.inputs[0][0]));
        Ok(())
    }
}

static PLUGINS: &[Plugin] = &[
    Plugin {
        id: BEEPER,
        name: "Beeper",
        about: "",
        inputs: &[],
        outputs: MONO,
        params: &[Param {
            id: "level",
            name: "",
            initial: 50.0,
            control: Control::Range { min: 0.0, max: 100.0, step: 1.0, unit: "%" },
        }],
        create: |_, _| Ok(Box::<Beeper>::default()),
    },
    Plugin {
        id: MIXER,
        name: "Mixer",
        about: "",
        inputs: &["голос", "второй"],
        outputs: MONO,
        params: &[],
        create: |_, _| Ok(Box::new(Mixer)),
    },
    Plugin {
        id: LISTENER,
        name: "Listener",
        about: "",
        inputs: MONO,
        outputs: &[],
        params: &[],
        create: |_, source| Ok(Box::new(Listener(source))),
    },
];

pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let exports = Exports { nodes: PLUGINS, ..Exports::NONE };
        add_nodes(loader::Plugin::new(Path::new("/test"), exports).unwrap()).unwrap();
    });
}

/// Switched on, with its defaults.
pub fn slot(id: &str) -> Slot {
    install();
    Slot { id: id.into(), of: None, on: true, values: Default::default() }
}

pub fn beeper(level: f32) -> Slot {
    Slot { values: [("level".into(), level)].into(), ..slot(BEEPER) }
}

/// One block through a node with one input and one output.
pub fn run(node: &mut dyn Node, input: &Samples) -> Samples {
    let mut output = [[0.0; CHUNK]];
    node.process(&mut Block { inputs: &[*input], outputs: &mut output, speech: 1.0 }).unwrap();
    output[0]
}
