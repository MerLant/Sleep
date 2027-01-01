use sleep_plugin::sound::{CHUNK, Node};
use sleep_plugin_level::Level;

fn level(target: f32) -> Level {
    let mut level = Level::default();
    level.configure(&[target]);
    level
}

/// Feeds blocks of a 997 Hz tone of this level; returns the last level, in dB. A tone has
/// 3 dB more at its peaks than in LUFS.
fn tone(leveller: &mut Level, level: f32, speech: f32, blocks: usize) -> f32 {
    let mut peak = 0.0;
    for b in 0..blocks {
        let turn = |n: usize| ((b * CHUNK + n) as f32 * 997.0 / 48_000.0).fract() * std::f32::consts::TAU;
        let mut samples = std::array::from_fn(|n| turn(n).sin() * 10f32.powf(level / 20.0));
        leveller.adjust(&mut samples, speech);
        peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    }
    20.0 * peak.log10()
}

#[test]
fn quiet_and_loud_voices_become_equal() {
    for input in [-34.0, -17.0, -3.0] {
        let out = tone(&mut level(-20.0), input, 1.0, 400);
        assert!((out + 17.0).abs() < 0.3, "{input} dB -> {out} dB");
    }
    let out = tone(&mut level(-20.0), -50.0, 1.0, 400);
    assert!((out + 30.0).abs() < 0.3, "the boost is limited: {out} dB");
}

#[test]
fn pauses_keep_the_gain_and_sudden_loudness_is_caught() {
    let mut level = level(-20.0);
    tone(&mut level, -30.0, 1.0, 400);
    let noise = tone(&mut level, -55.0, 0.0, 1000);
    assert!((noise + 42.0).abs() < 0.3, "noise went to {noise} dB");
    // Not speech, 27 dB louder: held at the headroom within 100 ms.
    let clip = tone(&mut level, -3.0, 0.0, 10);
    assert!((clip + 11.0).abs() < 1.0, "a clip went to {clip} dB");
    let voice = tone(&mut level, -30.0, 1.0, 400);
    assert!((voice + 17.0).abs() < 0.3, "the voice came back at {voice} dB");
}
