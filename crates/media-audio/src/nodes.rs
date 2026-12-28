//! The nodes built into the client.

use nnnoiseless::DenoiseState;
use sleep_plugin::{Block, Node};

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
}
