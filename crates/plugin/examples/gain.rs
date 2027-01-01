//! The smallest plugin: makes a sound louder or quieter.

use sleep_plugin::sound::{Block, Control, Kind, MONO, Node, Param};

sleep_plugin::export!(|client| {
    client.sound().offer(NODES);
    Ok(Box::new(()))
});

const NODES: &[Kind] = &[Kind {
    id: "example_gain",
    name: "Усиление",
    about: "Пример плагина",
    inputs: MONO,
    outputs: MONO,
    params: &[Param {
        id: "gain",
        name: "Усиление",
        initial: 0.0,
        control: Control::Range { min: -20.0, max: 20.0, step: 1.0, unit: "дБ" },
    }],
    recorded: false,
    create: |_, _| Ok(Box::new(Gain(1.0))),
}];

struct Gain(f32);

impl Node for Gain {
    fn configure(&mut self, values: &[f32]) {
        self.0 = 10f32.powf(values[0] / 20.0);
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        block.through().iter_mut().for_each(|s| *s *= self.0);
        Ok(())
    }
}
