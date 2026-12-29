//! A sound source for tests, installed through the plugin interface.

use std::path::Path;
use std::sync::Once;

use sleep_plugin::export::Exports;
use sleep_plugin::{Block, Control, Event, Files, Node, Param, Place, Plugin, Track, loader};

use crate::CHUNK;
use crate::extension::{Active, add_nodes};

pub const BEEPER: &str = "beeper";

/// A "file" is a name like `/440-50`: 50 blocks of a 440 Hz tone. 0 Hz gives a
/// constant signal. It replaces the voice; `/440-50-beside` leaves the voice alone.
#[derive(Default)]
struct Beeper {
    hz: f32,
    left: usize,
    phase: usize,
    level: f32,
    monitored: bool,
    beside: bool,
}

impl Node for Beeper {
    fn configure(&mut self, values: &[f32]) {
        (self.level, self.monitored) = (values[0] / 100.0, values[1] != 0.0);
    }

    fn event(&mut self, event: Event) {
        self.left = 0;
        if let Event::File(path) = event {
            let name = path.file_name().unwrap().to_str().unwrap();
            self.beside = name.ends_with("-beside");
            let (hz, blocks) = name.trim_end_matches("-beside").split_once('-').unwrap();
            (self.hz, self.left, self.phase) = (hz.parse().unwrap(), blocks.parse().unwrap(), 0);
        }
    }

    fn process(&mut self, block: &mut Block) -> Result<(), String> {
        if self.left == 0 {
            return Ok(());
        }
        self.left -= 1;
        let mut tone = [0.0; CHUNK];
        for (n, s) in tone.iter_mut().enumerate() {
            let turn = (self.phase + n) as f32 * self.hz / 48_000.0 * std::f32::consts::TAU;
            *s = if self.hz == 0.0 { self.level } else { turn.sin() * self.level };
        }
        self.phase += CHUNK;
        if self.beside {
            block.sounds[0] = tone;
            block.flags |= Block::SOUNDS;
        } else {
            block.samples[0] = tone;
            block.flags |= Block::ACTIVE;
        }
        if self.monitored {
            block.monitor[0] = tone;
            block.flags |= Block::MONITOR;
        }
        Ok(())
    }
}

static PLUGINS: &[Plugin] = &[Plugin {
    id: BEEPER,
    name: "Beeper",
    about: "",
    place: Place::Beside,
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
