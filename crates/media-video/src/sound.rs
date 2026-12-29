//! The sound that goes with a screen: the client's side of
//! [`sleep_plugin::sound`]. Every program is captured apart, so that each can have a
//! volume of its own, and mixed here.

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use sleep_plugin::SAMPLE_RATE;
use sleep_plugin::loader::{InUse, Plugin};
pub use sleep_plugin::sound::{App, Listen, Sounds};
use sleep_plugin::sound::{Sink, Sound, SoundEvent};
use sleep_plugin_kit::soft_clip;

use crate::Running;

/// A plugin that can capture the sound of programs.
#[derive(Clone, Copy)]
pub struct Listener {
    plugin: &'static Plugin,
    sound: Sound,
}

impl Listener {
    pub fn of(plugin: &'static Plugin) -> Option<Self> {
        Some(Self { plugin, sound: plugin.exports.sound? })
    }

    /// Programs that can be captured. Slow, and may ask for permission.
    pub fn apps(self) -> Result<Vec<App>, String> {
        let _in_use = InUse::new(&self.plugin.folder);
        self.plugin.run(self.sound.apps)
    }

    /// Hears nothing until it is told [what](Listening::set). Both functions run on any
    /// thread: `on_samples` gets 48 kHz, left and right in turn, and `on_failed` what
    /// cannot be captured, or not any more.
    pub fn open(
        self,
        on_samples: impl FnMut(&[f32]) + Send + 'static,
        on_failed: impl Fn(&Listen, String) + Send + Sync + 'static,
    ) -> Listening {
        let mixer = Mixer { inputs: BTreeMap::new(), on_samples: Box::new(on_samples) };
        Listening {
            listener: self,
            captures: BTreeMap::new(),
            mixer: Arc::new(Mutex::new(mixer)),
            on_failed: Arc::new(on_failed),
        }
    }
}

type Capture = Running<dyn Any + Send, SoundEvent>;
type OnSamples = Box<dyn FnMut(&[f32]) + Send>;
type OnFailed = Arc<dyn Fn(&Listen, String) + Send + Sync>;

/// Sound that is being captured. Dropping it stops the plugin and waits for it.
pub struct Listening {
    listener: Listener,
    /// `None` for what has failed: it is tried again once it was switched off.
    captures: BTreeMap<Listen, Option<Capture>>,
    mixer: Arc<Mutex<Mixer>>,
    on_failed: OnFailed,
}

impl Listening {
    /// From now on, this is heard. A new volume applies at once; to start or stop a
    /// capture takes a while.
    pub fn set(&mut self, sounds: &Sounds) {
        let mut sounds = sounds.clone();
        sounds.retain(|_, volume| *volume > 0);
        let app = |sound: &Listen| if let Listen::App(id) = sound { Some(id.clone()) } else { None };
        let apps: Vec<_> = sounds.keys().filter_map(app).collect();
        if apps.len() > 1 {
            // Without an answer they are only too loud.
            let within = self.listener.plugin.run(|| Ok((self.listener.sound.within)(&apps))).unwrap_or_default();
            sounds.retain(|sound, _| app(sound).is_none_or(|id| !within.contains(&id)));
        }
        lock(&self.mixer).set(&sounds);
        // Without the lock: this waits for the plugin, which may be about to send.
        self.captures.retain(|sound, _| sounds.contains_key(sound));
        for sound in sounds.into_keys() {
            if !self.captures.contains_key(&sound) {
                let capture = self.start(&sound).map_err(|e| (self.on_failed)(&sound, e)).ok();
                self.captures.insert(sound, capture);
            }
        }
    }

    fn start(&self, sound: &Listen) -> Result<Capture, String> {
        let Listener { plugin, sound: Sound { start, .. } } = self.listener;
        let (mixer, on_failed, name) = (self.mixer.clone(), self.on_failed.clone(), sound.clone());
        let on_event = move |event| match event {
            SoundEvent::Samples(samples) => lock(&mixer).push(&name, &samples, Instant::now()),
            SoundEvent::Ended(reason) => on_failed(&name, reason),
        };
        Running::start(plugin, on_event, |l| start(sound.clone(), Sink::new(l.events())))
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
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;

    use sleep_plugin::export::Exports;
    use sleep_plugin::video::Video;

    use super::*;

    static STOPPED: AtomicU32 = AtomicU32::new(0);

    struct Capture(Sink);
    impl Drop for Capture {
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
                Ok(Box::new(Capture(sink)))
            }
        },
    };

    fn app(id: &str) -> Listen {
        Listen::App(id.into())
    }

    #[test]
    fn sound_lasts_until_it_is_switched_off() {
        let video = Video { sharing: None, watch: Some(|_, _| Err("не сейчас".into())) };
        let exports = Exports { video: Some(video), sound: Some(SOUND), ..Exports::NONE };
        let listener = Listener::of(Plugin::new(Path::new("hearing"), exports).unwrap()).unwrap();
        assert_eq!(listener.apps().unwrap()[0].name, "Плеер");

        let ((tx, samples), (failed, failures)) = (mpsc::channel(), mpsc::channel());
        let mut listening =
            listener.open(move |s| drop(tx.send(s.to_vec())), move |sound, e| drop(failed.send((sound.clone(), e))));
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
