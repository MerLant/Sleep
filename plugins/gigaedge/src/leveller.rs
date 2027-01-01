//! Loudness normalisation that is told of speech by the client.

use std::collections::VecDeque;

use sleep_plugin::sound::{CHUNK, Samples};
use sleep_plugin_kit::loudness::{Weighting, factor, lufs};

/// Finds the gain that brings speech to the target.
#[derive(Default)]
pub struct Leveller {
    /// In LUFS.
    pub target: f32,
    weighting: Weighting,
    /// Power of the last blocks of speech. Pauses do not count, so they keep the gain
    /// and are not raised to the loudness of speech.
    speech: VecDeque<f64>,
    /// Power right now, whatever the sound.
    now: f64,
    gain_db: f32,
}

impl Leveller {
    const SPEECH: f32 = 0.5;
    /// Below this it is a distant voice or a mistake of the detector.
    const FLOOR: f32 = -60.0;
    /// Speech needed before it is trusted: 100 ms.
    const ENOUGH: usize = 10;
    /// Speech it is averaged over: 3 s.
    const MEMORY: usize = 300;
    const MAX_GAIN: f32 = 30.0;
    /// Sudden loudness may exceed the target by this much.
    const HEADROOM: f32 = 6.0;
    /// Largest changes per block, in dB: quick to protect, slower to raise.
    const RISE: f32 = 0.3;
    const FALL: f32 = 4.0;

    /// The gain that this block should have, in dB.
    fn wanted(&mut self, power: f64, speech: f32) -> f32 {
        if speech >= Self::SPEECH && lufs(power) > Self::FLOOR {
            if self.speech.len() == Self::MEMORY {
                self.speech.pop_front();
            }
            self.speech.push_back(power);
        }
        self.now += (power - self.now) * if power > self.now { 0.3 } else { 0.03 };
        let steady = if self.speech.len() < Self::ENOUGH {
            0.0
        } else {
            let mean = self.speech.iter().sum::<f64>() / self.speech.len() as f64;
            (self.target - lufs(mean)).clamp(-Self::MAX_GAIN, Self::MAX_GAIN)
        };
        steady.min(self.target + Self::HEADROOM - lufs(self.now))
    }

    pub fn run(&mut self, samples: &mut Samples, speech: f32) {
        let power = self.weighting.power(samples);
        let wanted = self.wanted(power, speech);
        let from = factor(self.gain_db);
        self.gain_db += (wanted - self.gain_db).clamp(-Self::FALL, Self::RISE);
        let step = (factor(self.gain_db) - from) / CHUNK as f32;
        for (n, s) in samples.iter_mut().enumerate() {
            *s *= from + step * (n + 1) as f32;
        }
    }
}
