//! The nodes built into the client.

use nnnoiseless::DenoiseState;
use sleep_dsp::filter::Biquad;
use sleep_plugin::sound::{Block, Node};

use crate::CHUNK;

/// Where sound comes into the graph or leaves it. The pipeline brings and takes it.
pub struct Edge;

impl Node for Edge {
    fn process(&mut self, _: &mut Block<'_>) -> Result<(), String> {
        Ok(())
    }
}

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
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        self.run(&block.inputs[0]);
        block.outputs[0] = self.output;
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

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        for s in block.through() {
            *s = self.filters.iter_mut().fold(f64::from(*s), |x, f| f.run(x)) as f32;
        }
        Ok(())
    }
}
