//! The smallest plugin: makes a track louder or quieter.

use sleep_plugin::{Block, Control, Node, Param, Place, Plugin};

sleep_plugin::export! {
    nodes: &[Plugin {
        id: "example_gain",
        name: "Усиление",
        about: "Пример плагина",
        place: Place::Anywhere,
        max_channels: 2,
        on_by_default: None,
        files: None,
        params: &[Param {
            id: "gain",
            name: "Усиление",
            initial: 0.0,
            control: Control::Range { min: -20.0, max: 20.0, step: 1.0, unit: "дБ" },
        }],
        create: |_| Ok(Box::new(Gain(1.0))),
    }],
}

struct Gain(f32);

impl Node for Gain {
    fn configure(&mut self, values: &[f32]) {
        self.0 = 10f32.powf(values[0] / 20.0);
    }

    fn process(&mut self, block: &mut Block) -> Result<(), String> {
        for samples in block.samples.iter_mut().take(block.channels as usize) {
            samples.iter_mut().for_each(|s| *s *= self.0);
        }
        Ok(())
    }
}
