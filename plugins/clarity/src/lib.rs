use sleep_plugin::sound::{Block, Control, Kind, MONO, Node, Param};
mod filter;
use filter::Biquad;

sleep_plugin::export!(|client| {
    client.sound().offer(NODES);
    Ok(Box::new(()))
});
pub const NODES: &[Kind] = &[Kind {
    id: "clarity",
    name: "Разборчивость",
    about: "Убирает гул и бубнёж, подчёркивает согласные",
    inputs: MONO,
    outputs: MONO,
    params: &[Param {
        id: "strength",
        name: "Сила",
        initial: 50.0,
        control: Control::Range { min: 0.0, max: 100.0, step: 10.0, unit: "%" },
    }],
    recorded: false,
    create: |_, _| Ok(Box::new(Clarity::new())),
}];
/// Equaliser for speech: removes rumble, thins out the boom of a close
/// microphone and brings consonants forward.
struct Clarity {
    filters: [Biquad; 3],
}

impl Clarity {
    fn new() -> Self {
        Self { filters: Self::filters(0.0) }
    }

    /// `strength` is 0 to 1; the rumble goes at any.
    fn filters(strength: f64) -> [Biquad; 3] {
        [Biquad::high_pass(80.0), Biquad::peak(300.0, 0.9, -4.0 * strength), Biquad::peak(3500.0, 0.7, 5.0 * strength)]
    }
}

impl Node for Clarity {
    fn configure(&mut self, values: &[f32]) {
        let tuned = Self::filters(f64::from(values[0]) / 100.0);
        self.filters.iter_mut().zip(&tuned).for_each(|(f, t)| f.retune(t));
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        for s in block.through() {
            *s = self.filters.iter_mut().fold(f64::from(*s), |x, f| f.run(x)) as f32;
        }
        Ok(())
    }
}
