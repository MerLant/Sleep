use std::path::PathBuf;
use std::sync::mpsc;

use sleep_plugin::events::Listener;
use sleep_plugin::sound::{self, Block, CHUNK, Node, Source};
use sleep_plugin::{Action, Client};
use sleep_plugin_level::SLEEP_PLUGIN;

/// The node that the plugin offers, with a target in LUFS.
fn level(target: f32) -> Box<dyn Node> {
    let (tx, actions) = mpsc::channel();
    let listener = Listener::new(move |a| drop(tx.send(a)));
    (SLEEP_PLUGIN.exports.open)(Client::new(listener.events(), PathBuf::new(), PathBuf::new())).unwrap();
    let Ok(Action::Sound(sound::Action::Offer([kind]))) = actions.try_recv() else { panic!("one node is offered") };
    assert_eq!(kind.params.iter().map(|p| p.id).collect::<Vec<_>>(), ["target"]);
    let mut node = (kind.create)(&PathBuf::new(), Source::Microphone).unwrap();
    node.configure(&[target]);
    node
}

/// Feeds a 997 Hz tone, 0 dB being full scale; returns the last level. A tone has 3 dB more
/// at its peaks than in LUFS.
fn tone(node: &mut Box<dyn Node>, level: f32, speech: f32, blocks: usize) -> f32 {
    let mut last = 0.0;
    for b in 0..blocks {
        let turn = |n: usize| ((b * CHUNK + n) as f32 * 997.0 / 48_000.0).fract() * std::f32::consts::TAU;
        let input = [std::array::from_fn(|n| turn(n).sin() * 10f32.powf(level / 20.0))];
        let mut output = [[0.0; CHUNK]];
        node.process(&mut Block { inputs: &input, outputs: &mut output, speech, volume: 1.0, packets: &mut vec![] })
            .unwrap();
        last = output[0].iter().fold(0.0f32, |m, s| m.max(s.abs()));
    }
    20.0 * last.log10()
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
