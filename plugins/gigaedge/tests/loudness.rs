use sleep_plugin::sound::CHUNK;
use sleep_plugin_gigaedge::loudness::{Weighting, factor, lufs};

/// Loudness of three seconds of a tone at this peak level.
fn tone(hz: f32, level: f32) -> f32 {
    let mut weighting = Weighting::default();
    let turn = |n: usize| (n as f32 * hz / 48_000.0).fract() * std::f32::consts::TAU;
    let power = |b: usize| weighting.power(&std::array::from_fn(|n| turn(b * CHUNK + n).sin() * factor(level)));
    lufs((0..300).map(power).sum::<f64>() / 300.0)
}

/// The reference of BS.1770: a full scale tone in one channel is -3.01 LUFS.
#[test]
fn loudness_is_measured_by_the_standard() {
    for level in [0.0, -20.0] {
        let got = tone(997.0, level);
        assert!((got + 3.01 - level).abs() < 0.1, "{level} dB: {got} LUFS");
    }
}

#[test]
fn the_ear_hears_rumble_worse_than_hiss() {
    assert!(tone(40.0, 0.0) < tone(997.0, 0.0) - 3.0);
    assert!(tone(5000.0, 0.0) > tone(997.0, 0.0) + 2.0);
}
