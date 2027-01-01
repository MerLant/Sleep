//! How long nodes hold sound back, found by comparing loudness.

use sleep_plugin::sound::CHUNK;
use sleep_plugin_meter::delay::{Delay, Trace, loudness};

/// Noise in syllables of uneven length and loudness.
fn speech(seconds: usize, mut seed: u32) -> Vec<f32> {
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as f32 / u32::MAX as f32
    };
    let (mut out, mut loud) = (vec![], 0.0f32);
    while out.len() < seconds * 48_000 {
        let (length, target) = (3000 + (next() * 9000.0) as usize, (next() - 0.3).max(0.0));
        for _ in 0..length {
            loud += 0.002 * (target - loud);
            out.push((next() * 2.0 - 1.0) * loud);
        }
    }
    out
}

fn delayed(x: &[f32], by: usize) -> Vec<f32> {
    std::iter::repeat_n(0.0, by).chain(x.iter().copied()).take(x.len()).collect()
}

fn measure(before: &[f32], after: &[f32]) -> Delay {
    let mut trace = Trace::default();
    before
        .as_chunks::<CHUNK>()
        .0
        .iter()
        .zip(after.as_chunks::<CHUNK>().0)
        .map(|(b, a)| trace.push(&[loudness(b), loudness(a)]))
        .last()
        .unwrap()
}

#[test]
fn delays_are_found_whatever_happens_to_the_voice() {
    // Include fast transients. A smooth envelope can match many nearby shifts.
    let mut x = speech(12, 1);
    for (n, s) in x.iter_mut().enumerate() {
        if n % 1559 < 320 {
            *s *= 0.1;
        }
    }
    let robot = |x: &[f32]| -> Vec<f32> {
        x.iter().enumerate().map(|(n, s)| s * (n as f32 * 70.0 * std::f32::consts::TAU / 48_000.0).sin()).collect()
    };
    let crushed = |x: &[f32]| -> Vec<f32> { x.iter().map(|s| (s * 8.0).tanh() * 0.3).collect() };
    let expected = [0, 10, 36, 150].into_iter().flat_map(|ms| [ms; 3]);
    let after: Vec<_> = [0, 10, 36, 150]
        .into_iter()
        .flat_map(|ms| {
            let late = delayed(&x, ms * 48);
            [robot(&late), crushed(&late), late]
        })
        .collect();
    for (found, ms) in after.iter().map(|y| measure(&x, y)).zip(expected) {
        let Delay::Ms(found) = found else { panic!("nothing found at {ms} ms") };
        assert!((found - ms as f32).abs() <= 0.5, "{found} instead of {ms} ms");
    }
}

#[test]
fn there_is_no_answer_rather_than_a_wrong_one() {
    let x = speech(30, 1);
    let (other, silence, late) = (speech(30, 2), vec![0.0; x.len()], delayed(&x, 300 * 48));
    let short = &x[..6 * 48_000];
    for y in [other, silence, late] {
        assert_eq!(measure(&x, &y), Delay::Unknown);
    }
    assert_eq!(measure(short, short), Delay::Measuring);
    let periodic: Vec<_> = (0..x.len()).map(|i| if i % 4800 < 2400 { 0.5 } else { 0.0 }).collect();
    assert_eq!(measure(&periodic, &periodic), Delay::Unknown);
}
