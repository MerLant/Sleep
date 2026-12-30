//! Brings all voices to the same loudness.

use sleep_plugin::{Block, CHUNK, Control, MONO, Node, Param, Plugin};
use sleep_plugin_kit::filter::Biquad;

sleep_plugin::export! {
    nodes: &[Plugin {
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
        create: |_, _| Ok(Box::new(Level::new())),
    }],
}

/// Loudness is measured as in ITU-R BS.1770.
/// Only speech counts, so pauses are not raised to the loudness of speech.
struct Level {
    target: f32,
    /// Makes the level follow what the ear finds loud.
    weighting: [Biquad; 2],
    /// Mean power of recent speech, and how many blocks it is made of.
    speech: f64,
    heard: u32,
    /// Power right now, whatever the sound.
    now: f64,
    gain_db: f32,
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

    fn new() -> Self {
        Self {
            target: 0.0,
            weighting: [
                Biquad::new(
                    [1.535_124_859_586_97, -2.691_696_189_406_38, 1.198_392_810_852_85],
                    [-1.690_659_293_182_41, 0.732_480_774_215_85],
                ),
                Biquad::new([1.0, -2.0, 1.0], [-1.990_047_454_833_98, 0.990_072_250_366_21]),
            ],
            speech: 0.0,
            heard: 0,
            now: 0.0,
            gain_db: 0.0,
        }
    }

    fn power(&mut self, samples: &[f32; CHUNK]) -> f64 {
        let [shelf, high_pass] = &mut self.weighting;
        samples.iter().map(|s| high_pass.run(shelf.run(f64::from(*s))).powi(2)).sum::<f64>() / CHUNK as f64
    }

    fn loudness(power: f64) -> f32 {
        (10.0 * power.log10() - 0.691) as f32
    }
}

impl Node for Level {
    fn configure(&mut self, values: &[f32]) {
        self.target = values[0];
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let speech = block.speech;
        let samples = block.through();
        let power = self.power(samples);
        if speech >= Self::SPEECH && Self::loudness(power) > Self::FLOOR {
            self.heard = (self.heard + 1).min(Self::MEMORY);
            self.speech += (power - self.speech) / f64::from(self.heard);
        }
        self.now += (power - self.now) * if power > self.now { 0.3 } else { 0.03 };

        let wanted = if self.heard < Self::ENOUGH {
            0.0
        } else {
            (self.target - Self::loudness(self.speech)).clamp(-Self::MAX_CUT, Self::MAX_BOOST)
        };
        let wanted = wanted.min(self.target + Self::HEADROOM - Self::loudness(self.now));
        let from = db(self.gain_db);
        self.gain_db += (wanted - self.gain_db).clamp(-Self::FALL, Self::RISE);
        let step = (db(self.gain_db) - from) / CHUNK as f32;
        for (n, s) in samples.iter_mut().enumerate() {
            *s *= from + step * (n + 1) as f32;
        }
        Ok(())
    }
}

fn db(gain: f32) -> f32 {
    10f32.powf(gain / 20.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds a 1 kHz tone, 0 dB being full scale; returns the last level.
    fn tone(node: &mut dyn Node, hz: f32, level: f32, speech: f32, blocks: usize) -> f32 {
        let mut last = 0.0;
        for b in 0..blocks {
            let turn = |n: usize| ((b * CHUNK + n) as f32 * hz / 48_000.0).fract() * std::f32::consts::TAU;
            let input = [std::array::from_fn(|n| turn(n).sin() * db(level))];
            let mut output = [[0.0; CHUNK]];
            node.process(&mut Block { inputs: &input, outputs: &mut output, speech }).unwrap();
            last = output[0].iter().fold(0.0f32, |m, s| m.max(s.abs()));
        }
        20.0 * last.log10()
    }

    fn level(target: f32) -> Level {
        let mut level = Level::new();
        level.configure(&[target]);
        level
    }

    /// The reference of BS.1770: a full scale tone in one channel is -3 LUFS.
    #[test]
    fn loudness_is_measured_by_the_standard() {
        let mut l = level(-20.0);
        tone(&mut l, 997.0, 0.0, 1.0, 300);
        assert!((Level::loudness(l.speech) + 3.01).abs() < 0.1, "{}", Level::loudness(l.speech));
    }

    #[test]
    fn quiet_and_loud_voices_become_equal() {
        for input in [-34.0, -17.0, -3.0] {
            let out = tone(&mut level(-20.0), 997.0, input, 1.0, 400);
            assert!((out + 17.0).abs() < 0.3, "{input} dB -> {out} dB");
        }
        let out = tone(&mut level(-20.0), 997.0, -50.0, 1.0, 400);
        assert!((out + 30.0).abs() < 0.3, "the boost is limited: {out} dB");
    }

    #[test]
    fn pauses_keep_the_gain_and_sudden_loudness_is_caught() {
        let mut l = level(-20.0);
        tone(&mut l, 997.0, -30.0, 1.0, 400);
        let noise = tone(&mut l, 997.0, -55.0, 0.0, 1000);
        assert!((noise + 42.0).abs() < 0.3, "noise went to {noise} dB");
        // Not speech, 27 dB louder: held at the headroom within 100 ms.
        let clip = tone(&mut l, 997.0, -3.0, 0.0, 10);
        assert!((clip + 11.0).abs() < 1.0, "a clip went to {clip} dB");
        let voice = tone(&mut l, 997.0, -30.0, 1.0, 400);
        assert!((voice + 17.0).abs() < 0.3, "the voice came back at {voice} dB");
    }
}
