//! How long nodes hold sound back, found by comparing loudness.

use std::sync::Arc;
use std::time::Duration;

use sleep_media_audio::Track;
use sleep_media_audio::delay::{Delay, Delays, Key, loudness};
use sleep_plugin::sound::CHUNK;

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

/// Measures all of these at once: before the node, after it, and how likely it was speech.
fn measure(all: &[(&[f32], &[f32], f32)]) -> Vec<Delay> {
    let mut delays = Delays::start();
    let key = |n: usize| (Track::Microphone, Arc::from(n.to_string()));
    for (n, (before, after, speech)) in all.iter().enumerate() {
        hear(&delays, &key(n), before, after, *speech);
    }
    // Everything is done in order, so once this is known the others are.
    let (last, x) = (key(all.len()), speech(12, 9));
    hear(&delays, &last, &x, &x, 1.0);
    wait(&mut delays, &last, Delay::Ms(0.0));
    (0..all.len()).map(|n| delays.get(&key(n))).collect()
}

fn hear(delays: &Delays, key: &Key, before: &[f32], after: &[f32], speech: f32) {
    for (b, a) in before.as_chunks::<CHUNK>().0.iter().zip(after.as_chunks::<CHUNK>().0) {
        delays.heard(key.clone(), [loudness(b), loudness(a)], speech);
    }
}

fn wait(delays: &mut Delays, key: &Key, wanted: Delay) {
    for _ in 0..3000 {
        if delays.get(key) == wanted {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{wanted:?} never came");
}

#[test]
fn delays_are_found_whatever_happens_to_the_voice() {
    let x = speech(12, 1);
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
    let all: Vec<_> = after.iter().map(|after| (&*x, &**after, 1.0)).collect();
    for (found, ms) in measure(&all).into_iter().zip(expected) {
        let Delay::Ms(found) = found else { panic!("nothing found at {ms} ms") };
        assert!((found - ms as f32).abs() <= 0.5, "{found} instead of {ms} ms");
    }
}

#[test]
fn there_is_no_answer_rather_than_a_wrong_one() {
    let x = speech(30, 1);
    let (other, silence, late) = (speech(30, 2), vec![0.0; x.len()], delayed(&x, 300 * 48));
    let short = &x[..6 * 48_000];
    // In the last two nobody speaks, or not for long enough.
    let found =
        measure(&[(&x, &other, 1.0), (&x, &silence, 1.0), (&x, &late, 1.0), (&x, &x, 0.0), (short, short, 1.0)]);
    let (unknown, measuring) = (Delay::Unknown, Delay::Measuring);
    assert_eq!(found, [unknown, unknown, unknown, measuring, measuring]);
}

#[test]
fn a_changed_node_is_measured_anew() {
    let (x, key): (_, Key) = (speech(12, 1), (Track::Microphone, Arc::from("node")));
    let mut delays = Delays::start();
    for ms in [20, 5] {
        let found = Delay::Ms(ms as f32);
        hear(&delays, &key, &x, &delayed(&x, ms * 48), 1.0);
        wait(&mut delays, &key, found);
        delays.interrupted(Track::Microphone);
        assert_eq!(delays.get(&key), found);
        delays.forget(key.clone());
        wait(&mut delays, &key, Delay::Measuring);
    }
}
