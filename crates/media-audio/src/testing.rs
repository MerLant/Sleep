//! A sound source for tests, installed through the plugin interface.

use std::path::Path;
use std::sync::Once;

use sleep_plugin::export::Exports;
use sleep_plugin::{Block, Control, Event, Files, Node, Param, Place, Plugin, Track, loader};

use crate::CHUNK;
use crate::extension::{Active, add_nodes};

pub const BEEPER: &str = "beeper";

/// A "file" is a name like `/440-50`: 50 blocks of a 440 Hz tone. 0 Hz gives a
/// constant signal.
#[derive(Default)]
struct Beeper {
    hz: f32,
    left: usize,
    phase: usize,
    level: f32,
    monitored: bool,
}

impl Node for Beeper {
    fn configure(&mut self, values: &[f32]) {
        (self.level, self.monitored) = (values[0] / 100.0, values[1] != 0.0);
    }

    fn event(&mut self, event: Event) {
        self.left = 0;
        if let Event::File(path) = event {
            let name = path.file_name().unwrap().to_str().unwrap();
            let (hz, blocks) = name.split_once('-').unwrap();
            (self.hz, self.left, self.phase) = (hz.parse().unwrap(), blocks.parse().unwrap(), 0);
        }
    }

    fn process(&mut self, block: &mut Block) -> Result<(), String> {
        if self.left == 0 {
            return Ok(());
        }
        self.left -= 1;
        for (n, s) in block.samples[0].iter_mut().enumerate() {
            let turn = (self.phase + n) as f32 * self.hz / 48_000.0 * std::f32::consts::TAU;
            *s = if self.hz == 0.0 { self.level } else { turn.sin() * self.level };
        }
        self.phase += CHUNK;
        block.flags |= Block::ACTIVE | Block::MUSIC;
        if self.monitored {
            block.monitor = block.samples;
            block.flags |= Block::MONITOR;
        }
        Ok(())
    }
}

static PLUGINS: &[Plugin] = &[Plugin {
    id: BEEPER,
    name: "Beeper",
    about: "",
    place: Place::AfterGate,
    max_channels: 1,
    on_by_default: Some(Track::Microphone),
    params: &[
        Param {
            id: "level",
            name: "",
            initial: 50.0,
            control: Control::Range { min: 0.0, max: 100.0, step: 1.0, unit: "%" },
        },
        Param { id: "monitor", name: "", initial: 1.0, control: Control::Switch },
    ],
    files: Some(Files {
        types: &["beep", "boop"],
        check: |path| if path == Path::new("/good") { Ok(()) } else { Err("плохой файл".into()) },
    }),
    create: |_| Ok(Box::<Beeper>::default()),
}];

pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let exports = Exports { nodes: PLUGINS, ..Exports::NONE };
        add_nodes(loader::Plugin::new(Path::new("/test"), exports).unwrap()).unwrap();
    });
}

pub fn beeper(level: f32, monitor: f32) -> Active {
    install();
    Active { id: BEEPER.into(), values: [("level".into(), level), ("monitor".into(), monitor)].into() }
}
