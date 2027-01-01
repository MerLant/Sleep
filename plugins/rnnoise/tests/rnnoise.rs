use sleep_plugin::sound::{Block, Source};
use sleep_plugin_rnnoise::NODES;
#[test]
fn gate_stays_closed_on_quiet_background() {
    use sleep_plugin::sound::CHUNK;
    let mut gate = (NODES[1].create)("".as_ref(), Source::Microphone).unwrap();
    for _ in 0..31 {
        let mut out = [[0.0; CHUNK]];
        let input = [0.000001; CHUNK];
        gate.process(&mut Block { inputs: &[input], outputs: &mut out, packets: &mut vec![], volume: 1.0 }).unwrap();
        assert_eq!(out[0], [0.0; CHUNK]);
    }
}

#[test]
fn suppression_is_a_separate_node() {
    use sleep_plugin::sound::CHUNK;
    let mut node = (NODES[0].create)("".as_ref(), Source::Microphone).unwrap();
    let mut out = [[0.0; CHUNK]];
    node.process(&mut Block { inputs: &[[0.1; CHUNK]], outputs: &mut out, packets: &mut vec![], volume: 1.0 }).unwrap();
    assert!(out[0].iter().all(|s| s.is_finite() && s.abs() < 0.01));
}

#[test]
fn gate_keeps_the_unfiltered_signal_for_300_ms_after_detection() {
    use sleep_plugin::sound::CHUNK;
    use sleep_plugin_rnnoise::speech::RnNoise;
    let mut detector = RnNoise::default();
    let mut gate = (NODES[1].create)("".as_ref(), Source::Microphone).unwrap();
    let mut last = None;
    for tick in 0..300 {
        let input = std::array::from_fn(|i| {
            let time = (tick * CHUNK + i) as f32 / 48000.0;
            if tick < 150 {
                (time * 200.0 * std::f32::consts::TAU).sin() * 0.02 * (time * 20.0).sin().abs()
            } else {
                0.000001
            }
        });
        if detector.run(&input) >= 0.6 {
            last = Some(tick);
        }
        let mut out = [[0.0; CHUNK]];
        gate.process(&mut Block { inputs: &[input], outputs: &mut out, packets: &mut vec![], volume: 1.0 }).unwrap();
        assert_eq!(out[0], if last.is_some_and(|t| tick - t <= 30) { input } else { [0.0; CHUNK] });
    }
    assert!(last.is_some_and(|t| t < 269));
}
