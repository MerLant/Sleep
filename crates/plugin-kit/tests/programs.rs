//! What the others hear of the programs that are chosen.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use sleep_plugin_kit::programs::{App, Listen, Listening, Sink, Sound, Sounds};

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
    apps: || Ok(vec![App { id: "1".into(), name: "Плеер".into() }]),
    within: |apps| apps.iter().filter(|a| *a == "game").cloned().collect(),
    start: |listen, sink| match listen {
        Listen::Everything => panic!("expected in this test"),
        Listen::App(id) if id == "game" => Err("слышно дважды".into()),
        Listen::App(_) => {
            sink.samples(vec![0.5; 2]);
            Ok(Box::new(Running(sink)))
        }
    },
};

fn app(id: &str) -> Listen {
    Listen::App(id.into())
}

#[test]
fn sound_lasts_until_it_is_switched_off() {
    let ((tx, samples), (failed, failures)) = (mpsc::channel(), mpsc::channel());
    let on_failed = move |sound: &Listen, e| drop(failed.send((sound.clone(), e)));
    let mut listening = Listening::new(SOUND, move |s| drop(tx.send(s.to_vec())), on_failed);
    listening.set(&Sounds::from([(app("1"), 100), (app("game"), 100), (app("silent"), 0)]));
    assert_eq!(samples.try_iter().collect::<Vec<_>>(), [[0.5; 2]]);
    // Another volume does not start it again.
    listening.set(&Sounds::from([(app("1"), 50)]));
    assert_eq!((samples.try_iter().count(), STOPPED.load(Ordering::Relaxed)), (0, 0));
    listening.set(&Sounds::new());
    assert_eq!((samples.try_iter().count(), STOPPED.load(Ordering::Relaxed)), (0, 1));
    assert!(failures.try_recv().is_err());

    // What fails is reported once.
    for volume in [10, 20] {
        listening.set(&Sounds::from([(Listen::Everything, volume)]));
    }
    let failures: Vec<_> = failures.try_iter().collect();
    assert!(matches!(&failures[..], [(Listen::Everything, e)] if e.contains("паника")));
    listening.set(&Sounds::from([(app("1"), 100)]));
    drop(listening);
    assert_eq!((samples.try_iter().count(), STOPPED.load(Ordering::Relaxed)), (1, 2));
}

/// Of programs that sound when the test wants them to.
static SINKS: Mutex<Vec<(Listen, Sink)>> = Mutex::new(vec![]);

const QUIET: Sound = Sound {
    apps: || Ok(vec![]),
    within: |_| vec![],
    start: |listen, sink| {
        SINKS.lock().unwrap().push((listen, sink));
        Ok(Box::new(()))
    },
};

fn listen_to(sounds: &Sounds) -> (Listening, mpsc::Receiver<Vec<f32>>) {
    let (tx, mixed) = mpsc::channel();
    let mut listening = Listening::new(QUIET, move |s| drop(tx.send(s.to_vec())), |_, e| panic!("{e}"));
    listening.set(sounds);
    (listening, mixed)
}

fn play(program: &str, samples: &[f32]) {
    let sinks = SINKS.lock().unwrap();
    sinks.iter().find(|(listen, _)| *listen == app(program)).unwrap().1.samples(samples.to_vec());
}

#[test]
fn a_silent_program_does_not_hold_up_another() {
    let (_listening, mixed) = listen_to(&Sounds::from([(app("a"), 100), (app("b"), 100)]));
    // `b` has never sounded.
    play("a", &[0.25; 4]);
    assert_eq!(mixed.try_recv().unwrap(), [0.25; 4]);
    play("b", &[0.5; 6]);
    // `a` is late now, and comes.
    assert!(mixed.try_recv().is_err());
    play("a", &[0.25; 4]);
    assert_eq!(mixed.try_recv().unwrap(), [0.75; 4]);
    // Then it stops.
    std::thread::sleep(Duration::from_millis(100));
    play("b", &[0.5; 2]);
    assert_eq!(mixed.try_recv().unwrap(), [0.5; 4]);
}

#[test]
fn a_new_volume_does_not_click() {
    let (mut listening, mixed) = listen_to(&Sounds::from([(app("loud"), 100)]));
    listening.set(&Sounds::from([(app("loud"), 50)]));
    (0..2).for_each(|_| play("loud", &[1.0; 200]));
    let on_the_way = mixed.try_recv().unwrap();
    assert!(on_the_way[0] > 0.95 && on_the_way.windows(2).all(|w| w[0] >= w[1] && w[0] - w[1] < 0.01));
    assert_eq!(mixed.try_recv().unwrap(), [0.25; 200]);
}
