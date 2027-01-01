//! Brings all voices to the same loudness.

pub mod loudness;

use crate::loudness::{Weighting, factor, lufs};
use sleep_plugin::sound::{Block, CHUNK, Control, Kind, MONO, Node, Param};

sleep_plugin::export!(|client| {
    client.sound().offer(NODES);
    Ok(Box::new(()))
});

const NODES: &[Kind] = &[Kind {
    id: "level",
    name: "Ровная громкость",
    about: "Тихих делает громче, громких тише, смягчает крики",
    inputs: MONO,
    outputs: MONO,
    params: &[Param {
        id: "target",
        name: "Целевая громкость",
        initial: -20.0,
        control: Control::Range { min: -30.0, max: -12.0, step: 1.0, unit: "дБ" },
    }],
    recorded: false,
    create: |_, _| Ok(Box::<Level>::default()),
}];

/// Only speech counts, so pauses are not raised to the loudness of speech.
pub struct Level {
    detector: Box<nnnoiseless::DenoiseState<'static>>,
    target: f32,
    weighting: Weighting,
    /// Mean power of recent speech, and how many blocks it is made of.
    speech: f64,
    heard: u32,
    /// Power right now, whatever the sound.
    now: f64,
    gain_db: f32,
}

impl Default for Level {
    fn default() -> Self {
        Self {
            detector: nnnoiseless::DenoiseState::new(),
            target: 0.0,
            weighting: Weighting::default(),
            speech: 0.0,
            heard: 0,
            now: 0.0,
            gain_db: 0.0,
        }
    }
}

impl Level {
    const SPEECH: f32 = 0.5;
    /// Below this it is a distant voice or a mistake of the detector.
    const FLOOR: f32 = -60.0;
    /// Speech needed before it is trusted: 100 ms.
    const ENOUGH: u32 = 10;
    /// Speech it is averaged over: 3 s.
    const MEMORY: u32 = 300;
    const MAX_BOOST: f32 = 20.0;
    const MAX_CUT: f32 = 30.0;
    /// A shout or a sound clip may exceed the target by this much.
    const HEADROOM: f32 = 6.0;
    /// Largest changes per block, in dB: quick to protect, slow to raise.
    const RISE: f32 = 0.1;
    const FALL: f32 = 4.0;
}

impl Node for Level {
    fn configure(&mut self, values: &[f32]) {
        self.target = values[0];
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        // RNNoise expects 16-bit levels. Keep the original samples for the leveller.
        let input = block.inputs[0].map(|s| s * 32768.0);
        let speech = self.detector.process_frame(&mut [0.0; CHUNK], &input);
        self.adjust(block.through(), speech);
        Ok(())
    }
}

impl Level {
    pub fn adjust(&mut self, samples: &mut [f32; CHUNK], speech: f32) {
        let power = self.weighting.power(samples);
        if speech >= Self::SPEECH && lufs(power) > Self::FLOOR {
            self.heard = (self.heard + 1).min(Self::MEMORY);
            self.speech += (power - self.speech) / f64::from(self.heard);
        }
        self.now += (power - self.now) * if power > self.now { 0.3 } else { 0.03 };

        let wanted = if self.heard < Self::ENOUGH {
            0.0
        } else {
            (self.target - lufs(self.speech)).clamp(-Self::MAX_CUT, Self::MAX_BOOST)
        };
        let wanted = wanted.min(self.target + Self::HEADROOM - lufs(self.now));
        let from = factor(self.gain_db);
        self.gain_db += (wanted - self.gain_db).clamp(-Self::FALL, Self::RISE);
        let step = (factor(self.gain_db) - from) / CHUNK as f32;
        for (n, s) in samples.iter_mut().enumerate() {
            *s *= from + step * (n + 1) as f32;
        }
    }
}
