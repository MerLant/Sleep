use sleep_plugin::sound::{Block, Kind, MONO, Node};
pub mod speech;
use speech::RnNoise;

sleep_plugin::export!(|client| {
    client.sound().offer(NODES);
    Ok(Box::new(()))
});
pub const NODES: &[Kind] = &[
    Kind {
        id: "rn_noise",
        name: "RNNoise",
        about: "Лёгкое подавление шума, задержка 10 мс",
        inputs: MONO,
        outputs: MONO,
        params: &[],
        recorded: false,
        create: |_, _| Ok(Box::new(Suppress(RnNoise::default()))),
    },
    Kind {
        id: "only_speech",
        name: "Только речь",
        about: "Пропускает исходный звук во время речи и 300 мс после неё",
        inputs: MONO,
        outputs: MONO,
        params: &[],
        recorded: false,
        create: |_, _| Ok(Box::new(Gate::default())),
    },
];

struct Suppress(RnNoise);
impl Node for Suppress {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        self.0.run(&block.inputs[0]);
        block.outputs[0] = self.0.output;
        Ok(())
    }
}
#[derive(Default)]
struct Gate {
    detector: RnNoise,
    remaining: u32,
}
impl Node for Gate {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        if self.detector.run(&block.inputs[0]) >= 0.6 {
            self.remaining = 30;
        } else if self.remaining > 0 {
            self.remaining -= 1;
        } else {
            return Ok(());
        }
        block.through();
        Ok(())
    }
}
