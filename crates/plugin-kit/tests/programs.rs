//! What the others hear of the programs that are chosen.

mod common;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};

use common::Heard;
use sleep_plugin::sound::CHUNK;
use sleep_plugin_kit::programs::{App, Listen, Listening, Sink, Sound, Sounds, node};

static STOPPED: AtomicU32 = AtomicU32::new(0);

struct Running(Sink);
impl Drop for Running {
    fn drop(&mut self) {
        STOPPED.fetch_add(1, Ordering::Relaxed);
        // Too late: must not reach the client.
        self.0.samples(vec![9.0; 2]);
    }
}

const SOUND: Sound = Sound {
    node: &node("test"),
    apps: || Ok(vec![App { id: "1".into(), name: "Плеер".into() }]),
    within: |apps| apps.iter().filter(|a| *a == "game").cloned().collect(),
    start: |listen, sink| match listen {
        Listen::Everything => panic!("expected in this test"),
        Listen::App(id) if id == "game" => Err("слышно дважды".into()),
        Listen::App(_) => {
            play(&sink, 10, [0.5; 2]);
            Ok(Box::new(Running(sink)))
        }
    },
};

fn app(id: &str) -> Listen {
    Listen::App(id.into())
}

/// All captures go to the same node.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// In blocks as systems deliver them.
fn play(sink: &Sink, blocks: usize, [left, right]: [f32; 2]) {
    (0..blocks).for_each(|_| sink.samples([left, right].repeat(CHUNK)));
}

#[test]
fn sound_lasts_until_it_is_switched_off() {
    let (failed, failures) = mpsc::channel();
    let on_failed = move |sound: &Listen, e| drop(failed.send((sound.clone(), e)));
    let _alone = alone();
    let mut heard = Heard::new(SOUND.node);
    let mut listening = Listening::new(SOUND, on_failed);
    listening.set(&Sounds::from([(app("1"), 100), (app("game"), 100), (app("silent"), 0)]));
    assert_eq!(settled(&mut heard, 2), [0.5; 2]);
    // Another volume does not start it again.
    listening.set(&Sounds::from([(app("1"), 40)]));
    assert_eq!((settled(&mut heard, 2), STOPPED.load(Ordering::Relaxed)), ([0.08; 2], 0));
    listening.set(&Sounds::new());
    assert_eq!((heard.next(), STOPPED.load(Ordering::Relaxed)), ([[0.0; CHUNK]; 2], 1));
    assert!(failures.try_recv().is_err());

    // What fails is reported once.
    for volume in [10, 20] {
        listening.set(&Sounds::from([(Listen::Everything, volume)]));
    }
    let failures: Vec<_> = failures.try_iter().collect();
    assert!(matches!(&failures[..], [(Listen::Everything, e)] if e.contains("паника")));
    listening.set(&Sounds::from([(app("1"), 100)]));
    assert_eq!(settled(&mut heard, 2), [0.5; 2]);
    drop(listening);
    assert_eq!((heard.next(), STOPPED.load(Ordering::Relaxed)), ([[0.0; CHUNK]; 2], 2));
}

/// Of programs that sound when the test wants them to.
static SINKS: Mutex<Vec<(Listen, Sink)>> = Mutex::new(vec![]);

const QUIET: Sound = Sound {
    node: &node("test"),
    apps: || Ok(vec![]),
    within: |_| vec![],
    start: |listen, sink| {
        SINKS.lock().unwrap().push((listen, sink));
        Ok(Box::new(()))
    },
};

fn listen_to(sounds: &Sounds) -> Listening {
    let mut listening = Listening::new(QUIET, |_, e| panic!("{e}"));
    listening.set(sounds);
    listening
}

fn sink(program: &str) -> Sink {
    SINKS.lock().unwrap().iter().find(|(listen, _)| *listen == app(program)).unwrap().1.clone()
}

/// The last sample of both sides after so many blocks.
fn settled(heard: &mut Heard, blocks: usize) -> [f32; 2] {
    let last = (0..blocks).map(|_| heard.next()).last().unwrap();
    last.map(|side| (side[CHUNK - 1] * 100.0).round() / 100.0)
}

#[test]
fn programs_sound_together_and_none_holds_up_another() {
    let _alone = alone();
    // `c` never sounds.
    let _listening = listen_to(&Sounds::from([(app("a"), 100), (app("b"), 100), (app("c"), 100)]));
    let mut heard = Heard::new(QUIET.node);
    assert_eq!(heard.next(), [[0.0; CHUNK]; 2]);
    play(&sink("a"), 11, [0.25, 0.0]);
    assert_eq!(settled(&mut heard, 5), [0.25, 0.0]);
    play(&sink("b"), 4, [0.25, 0.5]);
    assert_eq!(settled(&mut heard, 2), [0.5, 0.5]);
    // Then it stops, and the other one goes on.
    assert_eq!(settled(&mut heard, 3), [0.25, 0.0]);
}

#[test]
fn a_new_volume_does_not_click() {
    let _alone = alone();
    let mut listening = listen_to(&Sounds::from([(app("loud"), 100)]));
    let mut heard = Heard::new(QUIET.node);
    play(&sink("loud"), 10, [0.6; 2]);
    assert_eq!(settled(&mut heard, 5), [0.6; 2]);
    listening.set(&Sounds::from([(app("loud"), 50)]));
    let [on_the_way, _] = heard.next();
    assert!(on_the_way[0] > 0.55 && on_the_way.windows(2).all(|w| (w[0] - w[1]).abs() < 0.01));
    assert_eq!(settled(&mut heard, 1), [0.15; 2]);
}

#[test]
fn a_node_that_comes_later_is_heard() {
    let _alone = alone();
    let _listening = listen_to(&Sounds::from([(app("early"), 100)]));
    // Nobody is there: what is old would only be a delay.
    play(&sink("early"), 200, [0.5; 2]);
    assert_eq!(settled(&mut Heard::new(QUIET.node), 2), [0.5; 2]);
    // The node is removed, and added again.
    play(&sink("early"), 10, [0.25; 2]);
    assert_eq!(settled(&mut Heard::new(QUIET.node), 7), [0.25; 2]);
}
