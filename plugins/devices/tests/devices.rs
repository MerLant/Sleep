//! What can be checked without a device. The example `cable` does the rest.

use std::f32::consts::TAU;

use rubato::FixedAsync;
use sleep_plugin::sound::{CHUNK, Control, MAX_PORTS, chosen};
use sleep_plugin_devices::flow::Flow;
use sleep_plugin_devices::{NODES, fade};

fn tone(rate: u32, hz: f32, samples: usize) -> Vec<f32> {
    let step = f64::from(hz) / f64::from(rate);
    (0..samples).map(|n| ((n as f64 * step).fract() as f32 * TAU).sin() * 0.3).collect()
}

fn pitch(rate: u32, samples: &[f32]) -> f32 {
    let crossings = samples.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count() as f32;
    crossings * rate as f32 / samples.len() as f32
}

#[test]
fn every_node_chooses_its_device_and_its_volume() {
    for kind in NODES {
        assert!(kind.inputs.len().max(kind.outputs.len()) <= MAX_PORTS);
        let [device, volume] = kind.params else { panic!("two parameters") };
        assert!(matches!(device.control, Control::Choice { .. }) && device.initial == 0.0);
        assert!(volume.initial == 100.0);
    }
    // This is stored, so it must never change.
    assert_eq!(chosen("Микрофон MacBook Air"), chosen("Микрофон MacBook Air"));
    assert!(chosen("") != 0.0 && chosen("a") != chosen("b"));
}

#[test]
fn a_new_volume_is_reached_without_a_jump() {
    let mut sound = [0.3; 3 * CHUNK];
    for (block, (from, to)) in sound.chunks_mut(CHUNK).zip([(0.0, 1.0), (1.0, 1.0), (1.0, 0.0)]) {
        fade(block, from, to);
    }
    assert!(sound.windows(2).all(|w| (w[1] - w[0]).abs() < 0.001));
    assert!((sound[CHUNK - 1] - 0.3).abs() < 1e-5 && sound[3 * CHUNK - 1].abs() < 1e-5);
}

/// A device that is off by so many millionths, in both directions, for a minute.
fn run(rate: u32, block: usize, ppm: f64) {
    let (mut mic, mut out) = (
        Flow::new(rate, 48_000, FixedAsync::Output, 1, block).unwrap(),
        Flow::new(48_000, rate, FixedAsync::Input, 1, block).unwrap(),
    );
    let name = format!("{rate} Hz, {block} at once, {ppm}");
    let per_tick = f64::from(rate) / 100.0 * (1.0 + ppm / 1e6);
    let (input, sound) = (tone(rate, 440.0, 62 * rate as usize), tone(48_000, 440.0, 60 * 48_000));
    let (mut recorded, mut taken, mut heard) = (mic.target, 0, vec![]);
    let (mut played, mut ready) = (vec![0.0; out.target], 0);
    let mut due = 0.0;
    for (n, ours) in sound.chunks(CHUNK).enumerate() {
        due += per_tick;
        while due >= block as f64 {
            (recorded, ready, due) = (recorded + block, ready + block, due - block as f64);
        }
        let need = mic.next(recorded - taken).unwrap();
        assert!(taken + need <= recorded && ready <= played.len(), "{name}: dry after {n}");
        assert!((recorded - taken).max(played.len() - ready) <= 3 * mic.target.max(out.target), "{name}: late");
        heard.extend(mic.process(&input[taken..taken + need]).unwrap());
        taken += need;
        out.next(played.len() - ready).unwrap();
        played.extend(out.process(ours).unwrap());
    }
    for (rate, sound) in [(48_000, &heard), (rate, &played)] {
        assert!((pitch(rate, &sound[rate as usize..]) - 440.0).abs() < 1.5, "{name}");
        let steepest = sound[rate as usize..].windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
        // No clicks: nothing is steeper than the tone itself.
        assert!(steepest < 0.3 * TAU * 445.0 / rate as f32, "{name}: {steepest}");
    }
}

#[test]
fn devices_have_their_own_rate_and_clock() {
    std::thread::scope(|s| {
        for rate in [16_000, 44_100, 48_000, 96_000] {
            s.spawn(move || {
                for (block, ppm) in [(128, 200.0), (480, -200.0), (480, 200.0), (512, 0.0), (2048, -200.0)] {
                    run(rate, block, ppm);
                }
            });
        }
    });
}
