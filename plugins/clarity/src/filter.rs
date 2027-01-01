//! Second-order filters. The formulas are those of the Audio EQ Cookbook by
//! Robert Bristow-Johnson.

use std::f64::consts::{FRAC_1_SQRT_2, TAU};

/// All sound in the client is at 48 kHz.
const SAMPLE_RATE: u32 = 48_000;

#[derive(Clone)]
pub struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    state: [f64; 2],
}

impl Biquad {
    /// `a` without its leading 1.
    pub const fn new(b: [f64; 3], a: [f64; 2]) -> Self {
        Self { b, a, state: [0.0; 2] }
    }

    fn normalised(b: [f64; 3], a: [f64; 3]) -> Self {
        Self::new(b.map(|b| b / a[0]), [a[1] / a[0], a[2] / a[0]])
    }

    pub fn high_pass(hz: f64) -> Self {
        let (sin, cos) = (hz * TAU / f64::from(SAMPLE_RATE)).sin_cos();
        let alpha = sin / (2.0 * FRAC_1_SQRT_2);
        let edge = f64::midpoint(1.0, cos);
        Self::normalised([edge, -2.0 * edge, edge], [1.0 + alpha, -2.0 * cos, 1.0 - alpha])
    }

    /// Raises or lowers what is around `hz`.
    pub fn peak(hz: f64, q: f64, db: f64) -> Self {
        let (sin, cos) = (hz * TAU / f64::from(SAMPLE_RATE)).sin_cos();
        let (alpha, a) = (sin / (2.0 * q), 10f64.powf(db / 40.0));
        Self::normalised([1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a], [1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a])
    }

    /// Takes over the settings of `other` without a click.
    pub fn retune(&mut self, other: &Self) {
        (self.b, self.a) = (other.b, other.a);
    }

    pub fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.state[0];
        self.state[0] = self.b[1] * x - self.a[0] * y + self.state[1];
        self.state[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}
