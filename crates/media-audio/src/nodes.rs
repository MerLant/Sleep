//! The nodes built into the client.

use nnnoiseless::DenoiseState;
use sleep_plugin::{Block, Node};
use sleep_plugin_kit::filter::Biquad;

use crate::CHUNK;

/// Light noise suppression and a speech detector in one network.
pub struct RnNoise {
    state: Box<DenoiseState<'static>>,
    input: [f32; CHUNK],
    output: [f32; CHUNK],
}

impl RnNoise {
    pub fn new() -> Self {
        Self { state: DenoiseState::new(), input: [0.0; CHUNK], output: [0.0; CHUNK] }
    }

    /// Leaves the cleaned signal in `output`; returns the probability of speech.
    pub fn run(&mut self, samples: &[f32; CHUNK]) -> f32 {
        // RNNoise was trained on 16-bit sample values.
        for (i, s) in self.input.iter_mut().zip(samples) {
            *i = s * 32768.0;
        }
        let speech = self.state.process_frame(&mut self.output, &self.input);
        self.output.iter_mut().for_each(|s| *s /= 32768.0);
        speech
    }
}

impl Node for RnNoise {
    fn process(&mut self, block: &mut Block) -> Result<(), String> {
        self.run(&block.samples[0]);
        block.samples[0] = self.output;
        Ok(())
    }
}

/// Sends only speech: opens at once, closes after a hangover so word endings
/// are not clipped.
#[derive(Default)]
pub struct Gate {
    hold: u32,
}

impl Gate {
    const OPEN_AT: f32 = 0.6;
    /// 300 ms of blocks.
    const HANGOVER: u32 = 30;
}

impl Node for Gate {
    fn process(&mut self, block: &mut Block) -> Result<(), String> {
        self.hold = if block.speech >= Self::OPEN_AT { Self::HANGOVER } else { self.hold.saturating_sub(1) };
        if self.hold == 0 {
            block.flags &= !Block::ACTIVE;
        }
        Ok(())
    }
}

/// Equaliser for speech: removes rumble, thins out the boom of a close
/// microphone and brings consonants forward.
pub struct Clarity {
    filters: [Biquad; 3],
}

impl Clarity {
    pub fn new() -> Self {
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

    fn process(&mut self, block: &mut Block) -> Result<(), String> {
        for s in &mut block.samples[0] {
            *s = self.filters.iter_mut().fold(f64::from(*s), |x, f| f.run(x)) as f32;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_holds_then_closes() {
        let mut gate = Gate::default();
        let mut open = |speech| {
            let mut block = Block::mono([0.0; CHUNK], speech);
            gate.process(&mut block).unwrap();
            block.has(Block::ACTIVE)
        };
        assert!(!open(0.1));
        assert!(open(0.9));
        let held = (0..100).take_while(|_| open(0.0)).count();
        assert_eq!(held as u32, Gate::HANGOVER - 1);
    }

    #[test]
    fn clarity_removes_rumble_and_lifts_consonants() {
        for (hz, expected) in [(30.0, -17.0), (300.0, -4.0), (3500.0, 5.0)] {
            let mut clarity = Clarity::new();
            clarity.configure(&[100.0]);
            let mut peak = 0.0f32;
            for b in 0..50 {
                let turn = |n: usize| ((b * CHUNK + n) as f32 * hz / 48_000.0).fract() * std::f32::consts::TAU;
                let mut block = Block::mono(std::array::from_fn(|n| turn(n).sin() * 0.1), 1.0);
                clarity.process(&mut block).unwrap();
                peak = block.samples[0].iter().fold(0.0, |m, s| m.max(s.abs()));
            }
            let out = 20.0 * (peak / 0.1).log10();
            assert!((out - expected).abs() < 1.0, "{hz} Hz: {out} dB");
        }
    }
}
