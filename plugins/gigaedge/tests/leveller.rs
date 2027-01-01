use sleep_plugin::sound::CHUNK;
use sleep_plugin_gigaedge::leveller::Leveller;

fn leveller() -> Leveller {
    let mut new = Leveller::default();
    new.target = -15.0;
    new
}

/// Feeds blocks of a 997 Hz tone of this level; returns the last level, in dB. A tone has
/// 3 dB more at its peaks than in LUFS.
fn tone(leveller: &mut Leveller, level: f32, speech: f32, blocks: usize) -> f32 {
    let mut peak = 0.0;
    for b in 0..blocks {
        let turn = |n: usize| ((b * CHUNK + n) as f32 * 997.0 / 48_000.0).fract() * std::f32::consts::TAU;
        let mut samples = std::array::from_fn(|n| turn(n).sin() * 10f32.powf(level / 20.0));
        leveller.run(&mut samples, speech);
        peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    }
    20.0 * peak.log10()
}

#[test]
fn a_quiet_voice_is_raised_also_after_a_loud_one() {
    let mut leveller = leveller();
    for level in [-32.0, -6.0, -32.0] {
        let out = tone(&mut leveller, level, 1.0, 500);
        assert!((out + 12.0).abs() < 0.3, "{level} dB -> {out} dB");
    }
}

#[test]
fn pauses_keep_the_gain_and_sudden_loudness_is_caught() {
    let mut leveller = leveller();
    let silence = tone(&mut leveller, -55.0, 0.0, 500);
    assert!((silence + 55.0).abs() < 0.3, "raised to {silence} dB before anybody spoke");
    tone(&mut leveller, -32.0, 1.0, 500);
    let noise = tone(&mut leveller, -55.0, 0.0, 2000);
    assert!((noise + 35.0).abs() < 0.3, "noise went to {noise} dB");
    let clip = tone(&mut leveller, -3.0, 0.0, 10);
    assert!((clip + 6.0).abs() < 1.0, "a clip went to {clip} dB");
}
