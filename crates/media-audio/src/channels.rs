//! Devices have any number of channels; we hear one and play two.

use cpal::{FromSample, SizedSample};

/// Mono from the first two channels. Further ones are loopback or auxiliary
/// inputs on audio interfaces. A microphone plugged into one input leaves the
/// other silent, and averaging with silence would halve its level.
#[derive(Default)]
pub struct Downmix {
    left: f32,
    right: f32,
}

impl Downmix {
    /// Level smoothing: about 100 ms at 48 kHz.
    const RATE: f32 = 1.0 / 4800.0;
    /// 20 dB in power.
    const DOMINANT: f32 = 100.0;

    pub fn mix(&mut self, left: f32, right: f32) -> f32 {
        self.left += (left * left - self.left) * Self::RATE;
        self.right += (right * right - self.right) * Self::RATE;
        if self.left > self.right * Self::DOMINANT {
            left
        } else if self.right > self.left * Self::DOMINANT {
            right
        } else {
            (left + right) / 2.0
        }
    }
}

/// A single speaker, and any beyond the first two, get both sides.
pub fn spread<T: SizedSample + FromSample<f32>>([left, right]: [f32; 2], frame: &mut [T]) {
    frame.fill(T::from_sample_(f32::midpoint(left, right)));
    if let [l, r, ..] = frame {
        (*l, *r) = (T::from_sample_(left), T::from_sample_(right));
    }
}
