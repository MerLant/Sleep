//! Helps to write plugins, and is used by the client as well. It is no part of the
//! interface between the two: each has a copy of its own, and these may differ.

pub mod annexb;
pub mod clock;
pub mod filter;
pub mod loudness;
pub mod panel;
pub mod sharing;

/// Transparent below 0.8, then bends smoothly towards 1.0, so several loud
/// sounds do not produce hard clipping.
pub fn soft_clip(x: f32) -> f32 {
    const KNEE: f32 = 0.8;
    let a = x.abs();
    if a <= KNEE {
        return x;
    }
    x.signum() * (KNEE + (1.0 - KNEE) * ((a - KNEE) / (1.0 - KNEE)).tanh())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_clip_is_transparent_then_bounded() {
        assert_eq!(soft_clip(0.5), 0.5);
        assert!(soft_clip(4.0) <= 1.0 && soft_clip(-4.0) >= -1.0);
        assert!(soft_clip(0.9) < soft_clip(1.2));
    }
}
