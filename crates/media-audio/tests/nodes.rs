//! What nodes do to the sound of the user, and what happens to them meanwhile. Compared
//! sample by sample, which a codec would not allow.

mod common;

use std::sync::mpsc;
use std::time::Duration;

use common::*;
use sleep_media_audio::graph::{Graph, Slot};
use sleep_media_audio::{AudioEvent, Health, Settings};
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
    let mut studio = Studio::new(always(graph));
    beep("0-20");
    let out = studio.through(&voice());
    // The beeper goes to the room by itself, too.
    assert!(near(&out, voice().iter().map(|s| s + 2.0 * (s + 0.05) + 0.05)));
}

#[test]
fn a_listener_hears_its_place_and_changes_nothing() {
    const MARK: u32 = 1;
    let mut graph = chain(MIC, [slot(MIXER), listener(MARK)]);
    graph.connect(wire("in:0 > mixer:1")).unwrap();
    let mut studio = Studio::new(always(graph));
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
    for id in ["gone", "half", MIXER] {
        let off = Slot { on: false, ..slot(id) };
        assert_eq!(Studio::new(always(chain(MIC, [off]))).through(&voice()), voice(), "{id}");
    }
    let mut studio = Studio::new(always(chain(MIC, [slot("gone")])));
    assert_eq!(studio.through(&voice()), voice());
    studio.change(|s| s.graph = chain(MIC, [slot("gone"), slot("half")]));
    assert_ne!(studio.through(&voice()), voice());
    // Without a wire to it, the end is silent.
    studio.change(|s| s.graph = Graph { wires: vec![], nodes: vec![slot("half")] });
    assert_eq!(peak(&studio.through(&voice())), 0.0);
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
        let mut studio = Studio::new(Settings { graph, ..Settings::default() });
        beep("0-20");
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
    let mut studio = Studio::new(Settings { graph: audible(40.0, []), ..Settings::default() });
    beep("0-20");
    let mut heard = vec![];
    for n in 0..40 {
        if n == 10 {
            studio.change(|s| s.graph = audible(10.0, [slot("gain"), slot("half")]));
        }
        studio.devices.record(&SILENCE);
        heard.extend(studio.play_mono());
    }
    let long = |level: f32| heard.iter().filter(|s| (**s - level).abs() < 1e-3).count() / CHUNK;
    assert_eq!((long(0.4), long(0.1), long(0.0)), (10, 10, 20));
}

/// How often it has failed since, and how it is now.
fn look(studio: &mut Studio, id: &str) -> (usize, Option<Health>) {
    studio.devices.record(&[0.0; 10 * CHUNK]);
    let (mut errors, mut health) = (0, None);
    for event in studio.events() {
        match event {
            AudioEvent::NodeError(_) => errors += 1,
            AudioEvent::Nodes(nodes) => health = nodes.get(id).copied(),
            _ => {}
        }
    }
    (errors, health)
}

#[test]
fn a_failed_node_reports_once_and_is_passed_by() {
    let (start, wait) = mpsc::channel();
    *SLOW_MAY_START.lock().unwrap() = Some(wait);
    for id in [BROKEN, REFUSED, SLOW] {
        let mut studio = Studio::new(always(chain(MIC, [slot(id)])));
        if id == SLOW {
            // Nobody waits for it.
            assert_eq!(studio.through(&voice()), voice());
            assert_eq!(look(&mut studio, id), (0, Some(Health::Loading)));
            start.send(()).unwrap();
        }
        let mut errors = 0;
        for _ in 0..1000 {
            let (new, health) = look(&mut studio, id);
            errors += new;
            if health == Some(Health::Failed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(studio.through(&voice()), voice(), "{id}");
        assert_eq!(errors, 1, "{id}");
        assert_eq!(look(&mut studio, id).0, 0);
    }
}

#[test]
fn nodes_receive_what_all_speakers_played() {
    let mut graph = chain(MIC, [slot(ECHO)]);
    let pad = graph.add(BEEPER);
    graph.slot_mut(&pad).unwrap().values.insert("level".into(), 20.0);
    graph.connect(wire("beeper:0 > speakers:0")).unwrap();
    let mut studio = Studio::new(Settings { gains: [((1, String::new()), 0.5)].into(), ..always(graph) });
    // Remote speaker (1) plays a constant tone via Opus; local beeper adds 0.2 DC on speakers.
    let remote = spoken(440.0, 0.4, 40);
    beep("0-100");
    let mut expected_played = [0.0f32; CHUNK];
    let mut residual = vec![];
    for (time, data) in remote {
        studio.player(1).play(time, data);
        for _ in 0..2 {
            // Feed the previous tick's played audio back into the microphone as echo.
            studio.devices.record(&expected_played);
            let played_now = studio.play_mono();
            expected_played.copy_from_slice(&played_now);
        }
    }
    // Now run in check mode (hear: true, deafened: false) so `through` doesn't alter anything;
    // instead inspect `packets` sent from the echo-cancelled microphone: they should be silent!
    for (_, data) in studio.packets() {
        residual.push(data);
    }
    // Because `expected_played` was fed into the mic with exact 1-tick delay matching `Worker.played`,
    // `echo` subtracts `block.played` from `block.inputs[0]` leaving exact silence -> zero packets!
    assert!(residual.is_empty(), "echo should have been cancelled completely, got {} packets", residual.len());

    // Sanity check: while deafened, speakers play 0, so a 0.3 mic signal passes through untouched.
    studio.change(|s| s.deafened = true);
    studio.devices.record(&[0.0; 2 * CHUNK]);
    let _ = studio.packets();
    studio.devices.record(&tone(440.0, 0.3, 20 * FRAME));
    let sent = studio.packets();
    assert!(!sent.is_empty() && rms(&decoded(&sent)[10 * FRAME..]) > 0.15);
}
