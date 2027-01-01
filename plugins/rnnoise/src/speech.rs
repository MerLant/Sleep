use nnnoiseless::DenoiseState;
use sleep_plugin::sound::CHUNK;
/// Light noise suppression and a speech detector in one network.
pub struct RnNoise {
    state: Box<DenoiseState<'static>>,
    input: [f32; CHUNK],
    pub output: [f32; CHUNK],
}

impl Default for RnNoise {
    fn default() -> Self {
        Self { state: DenoiseState::new(), input: [0.0; CHUNK], output: [0.0; CHUNK] }
    }
}
impl RnNoise {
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
