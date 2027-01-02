#![cfg(feature = "bundled")]

use sleep_plugin::sound::{Block, CHUNK, SAMPLE_RATE, Source};
use sleep_plugin_aec::NODES;

fn rms(samples: &[f32]) -> f32 {
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

#[test]
fn echo_is_reduced() {
    let mut node = (NODES[0].create)("".as_ref(), Source::Microphone).unwrap();
    let mut last_in = 0.0;
    let mut last_out = 0.0;
    for tick in 0..150 {
        let played: [f32; CHUNK] = std::array::from_fn(|i| {
            let t = (tick * CHUNK + i) as f32 / SAMPLE_RATE as f32;
            let env = (t * 7.0 * std::f32::consts::TAU).sin().abs();
            ((t * 300.0 * std::f32::consts::TAU).sin() + 0.5 * (t * 730.0 * std::f32::consts::TAU).sin()) * 0.2 * env
        });
        let mic = played.map(|s| s * 0.5);
        let mut out = [[0.0; CHUNK]];
        let mut block = Block::new(&[mic], &mut out);
        block.played = played;
        node.process(&mut block).unwrap();
        assert!(out[0].iter().all(|s| s.is_finite()));
        if tick >= 100 {
            last_in += rms(&mic);
            last_out += rms(&out[0]);
        }
    }
    assert!(last_out < last_in * 0.5, "echo not reduced: in={last_in}, out={last_out}");
}
