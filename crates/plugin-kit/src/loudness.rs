//! Loudness as in ITU-R BS.1770: what the ear finds loud, not what a meter shows.

use sleep_plugin::sound::Samples;

use crate::filter::Biquad;

/// Weighs the sound by how well the ear hears it.
pub struct Weighting([Biquad; 2]);

impl Default for Weighting {
    fn default() -> Self {
        Self([
            Biquad::new(
                [1.535_124_859_586_97, -2.691_696_189_406_38, 1.198_392_810_852_85],
                [-1.690_659_293_182_41, 0.732_480_774_215_85],
            ),
            Biquad::new([1.0, -2.0, 1.0], [-1.990_047_454_833_98, 0.990_072_250_366_21]),
        ])
    }
}

impl Weighting {
    /// Mean power of a block, to be averaged and given to [`lufs`].
    pub fn power(&mut self, samples: &Samples) -> f64 {
        let [shelf, high_pass] = &mut self.0;
        samples.iter().map(|s| high_pass.run(shelf.run(f64::from(*s))).powi(2)).sum::<f64>() / samples.len() as f64
    }
}

pub fn lufs(power: f64) -> f32 {
    (10.0 * power.log10() - 0.691) as f32
}

/// The factor for a gain in dB.
pub fn factor(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}
