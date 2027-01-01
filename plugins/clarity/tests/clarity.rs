use sleep_plugin::sound::{Block, Source};
#[test]
fn removes_rumble_and_lifts_consonants() {
    use sleep_plugin::sound::CHUNK;
    for (hz, expected) in [(30.0, -17.0), (300.0, -4.0), (3500.0, 5.0)] {
        let mut node = (sleep_plugin_clarity::NODES[0].create)("".as_ref(), Source::Microphone).unwrap();
        node.configure(&[100.0]);
        let mut out = [[0.0; CHUNK]];
        for block in 0..50 {
            let tone = std::array::from_fn(|i| {
                0.1 * ((block * CHUNK + i) as f32 * std::f32::consts::TAU * hz / 48000.0).sin()
            });
            node.process(&mut Block { inputs: &[tone], outputs: &mut out, packets: &mut vec![], volume: 1.0 }).unwrap();
        }
        let peak = out[0].iter().fold(0.0_f32, |p, s| p.max(s.abs()));
        let gain = 20.0 * (peak / 0.1).log10();
        assert!((gain - expected).abs() < 1.0, "{hz}: {gain}");
    }
}
