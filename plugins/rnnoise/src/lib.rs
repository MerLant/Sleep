use sleep_plugin::sound::{Block, Kind, Node};
pub mod speech;
use speech::RnNoise;

sleep_plugin::export!(nodes = NODES);
pub const NODES: &[Kind] = &[
    Kind {
        name: "RNNoise",
        about: "Лёгкое подавление шума, задержка 10 мс",
        ..Kind::mono("rn_noise", |_, _| Ok(Box::new(RnNoise::default())))
    },
    Kind {
        name: "Только речь",
        about: "Пропускает исходный звук во время речи и 300 мс после неё",
        ..Kind::mono("only_speech", |_, _| Ok(Box::new(Gate::default())))
    },
];

impl Node for RnNoise {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        self.run(&block.inputs[0]);
        block.outputs[0] = self.output;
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
