//! The sound of other programs, to go with a screen that the same plugin shows. It need
//! not belong to what is shown. Every program is captured apart, so that each can have a
//! volume of its own, and mixed here.

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use sleep_plugin::events;
use sleep_plugin::sound::SAMPLE_RATE;

use crate::{attempt, soft_clip};

/// A program whose sound can be captured.
#[derive(Debug, Clone, PartialEq)]
pub struct App {
    pub id: String,
    pub name: String,
}

/// What to capture. Never the client itself: the others would hear themselves.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Listen {
    /// All that the computer plays, but not the client.
    Everything,
    /// One program, by the `id` of an [`App`].
    App(String),
}

/// What is heard, and how loud: from 1 to 100 percent of what it is on the computer.
/// Every one is captured apart, and mixed by [`Listening`].
pub type Sounds = BTreeMap<Listen, u32>;

enum SoundEvent {
    Samples(Vec<f32>),
    Ended(String),
}

/// Takes the sound of one capture, from any thread. Silent once it is stopped.
#[derive(Clone)]
pub struct Sink(events::Events<SoundEvent>);

impl Sink {
    /// 48 kHz, left and right in turn, as it is captured. While nothing sounds,
    /// send silence or nothing at all.
    pub fn samples(&self, samples: Vec<f32>) {
        if !samples.is_empty() {
            self.0.send(SoundEvent::Samples(samples));
        }
    }

    /// It is over, without having been stopped.
    pub fn ended(&self, reason: &str) {
        self.0.send(SoundEvent::Ended(reason.into()));
    }
}

/// The part of a plugin that captures sound.
#[derive(Clone, Copy)]
pub struct Sound {
    /// Programs that can be captured, without the client itself. Runs on any
    /// thread, may be slow and may ask the user for permission.
    pub apps: fn() -> Result<Vec<App>, String>,
    /// Which of these programs would be heard with another one of them anyway, such as a
    /// game with its launcher. They are not captured apart, or they would be heard twice.
    pub within: fn(&[String]) -> Vec<String>,
    /// Captures until the result is dropped. Runs on any thread; several may exist at once.
    pub start: fn(Listen, Sink) -> Result<Box<dyn Any + Send>, String>,
}

/// Dropping it silences the capture, and then stops it: fields are dropped in this order.
struct Capture {
    _listener: events::Listener<SoundEvent>,
    _inner: Box<dyn Any + Send>,
}

type OnSamples = Box<dyn FnMut(&[f32]) + Send>;
type OnFailed = Arc<dyn Fn(&Listen, String) + Send + Sync>;

/// Sound that is being captured, until it is dropped.
pub struct Listening {
    sound: Sound,
    /// `None` for what has failed: it is tried again once it was switched off.
    captures: BTreeMap<Listen, Option<Capture>>,
    mixer: Arc<Mutex<Mixer>>,
    on_failed: OnFailed,
}

impl Listening {
    /// Hears nothing until it is told [what](Self::set). Both functions run on any
    /// thread: `on_samples` gets 48 kHz, left and right in turn, and `on_failed` what
    /// cannot be captured, or not any more.
    pub fn new(
        sound: Sound,
        on_samples: impl FnMut(&[f32]) + Send + 'static,
        on_failed: impl Fn(&Listen, String) + Send + Sync + 'static,
    ) -> Self {
        let mixer = Mixer { inputs: BTreeMap::new(), on_samples: Box::new(on_samples) };
        Self { sound, captures: BTreeMap::new(), mixer: Arc::new(Mutex::new(mixer)), on_failed: Arc::new(on_failed) }
    }

    /// From now on, this is heard. A new volume applies at once; to start or stop a
    /// capture takes a while.
    pub fn set(&mut self, sounds: &Sounds) {
        let mut sounds = sounds.clone();
        sounds.retain(|_, volume| *volume > 0);
        let app = |sound: &Listen| if let Listen::App(id) = sound { Some(id.clone()) } else { None };
        let apps: Vec<_> = sounds.keys().filter_map(app).collect();
        if apps.len() > 1 {
            // Without an answer they are only too loud.
            let within = attempt(|| Ok((self.sound.within)(&apps))).unwrap_or_default();
            sounds.retain(|sound, _| app(sound).is_none_or(|id| !within.contains(&id)));
        }
        lock(&self.mixer).set(&sounds);
        // Without the lock: this waits for the capture, which may be about to send.
        self.captures.retain(|sound, _| sounds.contains_key(sound));
        for sound in sounds.into_keys() {
            if !self.captures.contains_key(&sound) {
                let capture = self.start(&sound).map_err(|e| (self.on_failed)(&sound, e)).ok();
                self.captures.insert(sound, capture);
            }
        }
    }

    fn start(&self, sound: &Listen) -> Result<Capture, String> {
        let (mixer, on_failed, name) = (self.mixer.clone(), self.on_failed.clone(), sound.clone());
        let on_event = move |event| match event {
            SoundEvent::Samples(samples) => lock(&mixer).push(&name, &samples, Instant::now()),
            SoundEvent::Ended(reason) => on_failed(&name, reason),
        };
        let listener = events::Listener::new(on_event);
        let inner = attempt(|| (self.sound.start)(sound.clone(), Sink(listener.events())))?;
        Ok(Capture { _listener: listener, _inner: inner })
    }
}

fn lock(mixer: &Mutex<Mixer>) -> MutexGuard<'_, Mixer> {
    mixer.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What one capture has brought and is not mixed yet.
struct Input {
    /// Of the last sample, and what it is on its way to.
    gain: f32,
    wanted: f32,
    samples: Vec<f32>,
    /// When samples came last.
    last: Option<Instant>,
}

struct Mixer {
    inputs: BTreeMap<Listen, Input>,
    on_samples: OnSamples,
}

impl Mixer {
    /// One that is a little late is waited for; one that is silent is not.
    const PATIENCE: Duration = Duration::from_millis(60);
    /// Clocks may differ a little. What gets this far ahead of the others loses samples:
    /// 200 ms.
    const AHEAD: usize = 2 * SAMPLE_RATE as usize / 5;

    /// Squared: closer to how loudness is perceived.
    fn gain(percent: u32) -> f32 {
        (percent.min(100) as f32 / 100.0).powi(2)
    }

    fn set(&mut self, sounds: &Sounds) {
        self.inputs.retain(|sound, _| sounds.contains_key(sound));
        for (sound, volume) in sounds {
            let wanted = Self::gain(*volume);
            let new = || Input { gain: wanted, wanted, samples: vec![], last: None };
            self.inputs.entry(sound.clone()).or_insert_with(new).wanted = wanted;
        }
    }

    fn push(&mut self, sound: &Listen, samples: &[f32], now: Instant) {
        // It may have been switched off just now.
        let Some(input) = self.inputs.get_mut(sound) else { return };
        input.last = Some(now);
        // In small steps, as a jump would click.
        let step = (input.wanted - input.gain) / (samples.len() / 2).max(1) as f32;
        for frame in samples.as_chunks::<2>().0 {
            input.gain += step;
            input.samples.extend(frame.iter().map(|s| s * input.gain));
        }
        input.gain = input.wanted;

        let late = |i: &Input| i.last.is_some_and(|last| now.saturating_duration_since(last) < Self::PATIENCE);
        let ready = self.inputs.values().filter(|i| !i.samples.is_empty() || late(i)).map(|i| i.samples.len()).min();
        let mut mixed = vec![0.0; ready.unwrap_or(0)];
        for input in self.inputs.values_mut() {
            let n = input.samples.len().min(mixed.len());
            mixed.iter_mut().zip(input.samples.drain(..n)).for_each(|(m, s)| *m += s);
        }
        if self.inputs.len() > 1 {
            mixed.iter_mut().for_each(|s| *s = soft_clip(*s));
        }
        for input in self.inputs.values_mut() {
            input.samples.drain(..input.samples.len().saturating_sub(Self::AHEAD));
        }
        if !mixed.is_empty() {
            (self.on_samples)(&mixed);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;

    use super::*;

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

    fn mixer(sounds: &Sounds) -> (Mixer, mpsc::Receiver<Vec<f32>>) {
        let (tx, mixed) = mpsc::channel();
        let mut mixer = Mixer { inputs: BTreeMap::new(), on_samples: Box::new(move |s| drop(tx.send(s.to_vec()))) };
        mixer.set(sounds);
        (mixer, mixed)
    }

    #[test]
    fn a_silent_program_does_not_hold_up_another() {
        let (a, b) = (app("a"), app("b"));
        let (mut mixer, mixed) = mixer(&Sounds::from([(a.clone(), 100), (b.clone(), 100)]));
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        // `b` has never sounded.
        mixer.push(&a, &[0.25; 4], at(0));
        assert_eq!(mixed.try_recv().unwrap(), [0.25; 4]);
        mixer.push(&b, &[0.5; 6], at(10));
        // `a` is late now, and comes.
        assert!(mixed.try_recv().is_err());
        mixer.push(&a, &[0.25; 4], at(20));
        assert_eq!(mixed.try_recv().unwrap(), [0.75; 4]);
        // Then it stops.
        mixer.push(&b, &[0.5; 2], at(100));
        assert_eq!(mixed.try_recv().unwrap(), [0.5; 4]);
    }

    #[test]
    fn a_new_volume_does_not_click() {
        let a = app("a");
        let (mut mixer, mixed) = mixer(&Sounds::from([(a.clone(), 100)]));
        mixer.set(&Sounds::from([(a.clone(), 50)]));
        for _ in 0..2 {
            mixer.push(&a, &[1.0; 200], Instant::now());
        }
        let on_the_way = mixed.try_recv().unwrap();
        assert!(on_the_way[0] > 0.95 && on_the_way.windows(2).all(|w| w[0] >= w[1] && w[0] - w[1] < 0.01));
        assert_eq!(mixed.try_recv().unwrap(), [0.25; 200]);
    }
}
