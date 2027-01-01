//! What nodes do to the sound of the user, and what happens to them meanwhile. Compared
//! sample by sample, which a codec would not allow.

mod common;

use std::sync::mpsc;
use std::time::Duration;

use common::*;
use sleep_media_audio::graph::{Graph, Slot};
use sleep_media_audio::{AudioEvent, CLARITY, Health, RNNOISE, Settings};
use sleep_plugin::sound::CHUNK;

fn voice() -> Vec<f32> {
    tone(700.0, 0.1, 20 * CHUNK)
}

fn near(a: &[f32], b: impl IntoIterator<Item = f32>) -> bool {
    a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-6)
}

#[test]
fn branches_meet_in_a_node_with_two_inputs() {
    // The mixer comes first in the list, but has to run last.
    let mut graph = chain(MIC, [slot(MIXER), beeper(5.0)]);
    graph.connect(wire("beeper:0 > mixer:1")).unwrap();
    graph.connect(wire("in:0 > mixer:1")).unwrap();
    let mut studio = Studio::ready(always(graph));
    studio.message(BEEPER, "0-20");
    let out = studio.through(&voice());
    assert!(near(&out, voice().iter().map(|s| s + 2.0 * (s + 0.05))));
}

#[test]
fn a_listener_hears_its_place_and_changes_nothing() {
    const MARK: u32 = 1;
    let mut graph = chain(MIC, [slot(MIXER), listener(MARK)]);
    graph.connect(wire("in:0 > mixer:1")).unwrap();
    let mut studio = Studio::ready(always(graph));
    let louder = || voice().into_iter().map(|s| 3.0 * s);
    let check = |studio: &mut Studio, expected: f32| {
        assert!(near(&studio.through(&voice()), louder()));
        studio.devices.record(&[0.1; CHUNK]);
        let [heard] = heard_by(MARK)[..] else { panic!("one listener") };
        assert!((heard.peak - expected).abs() < 1e-6, "{heard:?}");
    };
    check(&mut studio, 0.3);
    studio.change(|s| s.graph.put_into(LISTENER, &wire("in:0 > mixer:0")));
    check(&mut studio, 0.1);
}

#[test]
fn what_is_off_or_unknown_lets_through() {
    for id in ["gone", RNNOISE, MIXER] {
        let off = Slot { on: false, ..slot(id) };
        assert_eq!(Studio::ready(always(chain(MIC, [off]))).through(&voice()), voice(), "{id}");
    }
    let mut studio = Studio::ready(always(chain(MIC, [slot("gone")])));
    assert_eq!(studio.through(&voice()), voice());
    studio.change(|s| s.graph = chain(MIC, [slot("gone"), slot(RNNOISE)]));
    assert_ne!(studio.through(&voice()), voice());
    // Without a wire to it, the end is silent.
    studio.change(|s| s.graph = Graph { wires: vec![], nodes: vec![slot(RNNOISE)] });
    assert_eq!(peak(&studio.through(&voice())), 0.0);
}

#[test]
fn clarity_removes_rumble_and_lifts_consonants() {
    let clarity = Slot { values: [("strength".into(), 100.0)].into(), ..slot(CLARITY) };
    let mut studio = Studio::new(always(chain(MIC, [clarity])));
    for (hz, expected) in [(30.0, -17.0), (300.0, -4.0), (3500.0, 5.0)] {
        let out = studio.through(&tone(hz, 0.1, 50 * CHUNK));
        let gain = 20.0 * (peak(&out[45 * CHUNK..]) / 0.1).log10();
        assert!((gain - expected).abs() < 1.0, "{hz} Hz: {gain} dB");
    }
}

/// With a beeper of this level that the user hears, too.
fn audible(level: f32, others: impl IntoIterator<Item = Slot>) -> Graph {
    let mut graph = chain(MIC, [beeper(level)].into_iter().chain(others));
    graph.connect(wire("beeper:0 > speakers:0")).unwrap();
    graph
}

#[test]
fn the_user_hears_every_sample_once() {
    for wired in [false, true] {
        let graph = if wired { audible(50.0, []) } else { chain(MIC, [beeper(50.0)]) };
        let mut studio = Studio::ready(Settings { graph, ..Settings::default() });
        studio.message(BEEPER, "0-20");
        let mut heard = 0.0;
        for _ in 0..40 {
            studio.devices.record(&SILENCE);
            heard += studio.play_mono().iter().sum::<f32>();
        }
        assert_eq!(heard, f32::from(wired) * 0.5 * 20.0 * CHUNK as f32);
    }
}

#[test]
fn changes_do_not_interrupt_a_clip() {
    let mut studio = Studio::ready(Settings { graph: audible(40.0, []), ..Settings::default() });
    studio.message(BEEPER, "0-20");
    let mut heard = vec![];
    for n in 0..40 {
        if n == 10 {
            studio.change(|s| s.graph = audible(10.0, [slot(CLARITY), slot(RNNOISE)]));
        }
        studio.devices.record(&SILENCE);
        heard.extend(studio.play_mono());
    }
    let long = |level: f32| heard.iter().filter(|s| (**s - level).abs() < 1e-3).count() / CHUNK;
    assert_eq!((long(0.4), long(0.1), long(0.0)), (10, 10, 20));
}

#[test]
fn a_new_volume_is_reached_without_a_jump() {
    let mut studio = Studio::ready(Settings { graph: audible(10.0, []), ..Settings::default() });
    studio.message(BEEPER, "0-60");
    let mut heard = vec![];
    for n in 0..40 {
        if let Some(gain) = [(20, 0.0), (30, 4.0)].iter().find(|(at, _)| *at == n).map(|(_, gain)| *gain) {
            studio.change(|s| s.monitor_gain = gain);
        }
        studio.devices.record(&SILENCE);
        heard.push(studio.play_mono());
    }
    let last = |n: usize| *heard[n].last().unwrap();
    assert_eq!([last(19), last(20), last(29), last(39)], [0.1, 0.0, 0.0, 0.4]);
    assert!(heard[19..].concat().windows(2).all(|w| (w[1] - w[0]).abs() < 0.001));
}

/// How often it has failed since, and how it is now.
fn look(studio: &mut Studio, id: &str) -> (usize, Health) {
    studio.devices.record(&[0.0; 10 * CHUNK]);
    let (mut errors, mut health) = (0, None);
    for event in studio.events() {
        match event {
            AudioEvent::NodeError(_) => errors += 1,
            AudioEvent::Meters(m) => health = m.nodes.iter().find(|n| &*n.id == id).map(|n| n.health),
            _ => {}
        }
    }
    (errors, health.expect("it is measured"))
}

#[test]
fn a_failed_node_reports_once_and_is_passed_by() {
    let (start, wait) = mpsc::channel();
    *SLOW_MAY_START.lock().unwrap() = Some(wait);
    for id in [BROKEN, REFUSED, SLOW] {
        let mut studio = Studio::new(Settings { metered: true, ..always(chain(MIC, [slot(id)])) });
        if id == SLOW {
            // Nobody waits for it.
            assert_eq!(studio.through(&voice()), voice());
            assert_eq!(look(&mut studio, id), (0, Health::Loading));
            start.send(()).unwrap();
        }
        let mut errors = 0;
        for _ in 0..1000 {
            let (new, health) = look(&mut studio, id);
            errors += new;
            if health == Health::Failed {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(studio.through(&voice()), voice(), "{id}");
        assert_eq!((errors, look(&mut studio, id)), (1, (0, Health::Failed)), "{id}");
    }
}
