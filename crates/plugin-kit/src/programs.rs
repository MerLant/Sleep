//! The sound of other programs, to go with a screen that the same plugin shows. It need
//! not belong to what is shown. Every program is captured apart, so that each can have a
//! volume of its own. All of it comes from a [node]: where it goes is up to the user.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rtrb::RingBuffer;
use sleep_plugin::events;
use sleep_plugin::sound::{Block, Kind, Node, SAMPLE_RATE, STEREO};

use crate::flow::{Inlet, fade};
use crate::{attempt, soft_clip};

/// The most that systems deliver at once: 20 ms.
const BLOCK: usize = 960;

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
    /// Made by [`node`].
    pub node: &'static Kind,
    /// Programs that can be captured, without the client itself. Runs on any
    /// thread, may be slow and may ask the user for permission.
    pub apps: fn() -> Result<Vec<App>, String>,
    /// Which of these programs would be heard with another one of them anyway, such as a
    /// game with its launcher. They are not captured apart, or they would be heard twice.
    pub within: fn(&[String]) -> Vec<String>,
    /// Captures until the result is dropped. Runs on any thread; several may exist at once.
    pub start: fn(Listen, Sink) -> Result<Box<dyn Send>, String>,
}

/// The node that plays what is captured, for the plugin to offer. No other plugin may have one
/// with this `id`.
pub const fn node(id: &'static str) -> Kind {
    Kind {
        id,
        name: "Звук экрана",
        about: "Звук программ, которые вы выбрали, когда показываете экран",
        inputs: &[],
        outputs: STEREO,
        params: &[],
        recorded: true,
        create: |_, _| Ok(Box::new(Programs(vec![]))),
    }
}

/// The sound of a capture.
struct Program {
    inlet: Inlet,
    /// What the user wants, in percent, and the factor that it is now.
    volume: Arc<AtomicU32>,
    now: f32,
}

/// Those that no node has yet.
static WAITING: Mutex<Vec<Program>> = Mutex::new(vec![]);

fn waiting() -> MutexGuard<'static, Vec<Program>> {
    WAITING.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Programs(Vec<Program>);

/// Another one goes on with them.
impl Drop for Programs {
    fn drop(&mut self) {
        waiting().append(&mut self.0);
    }
}

impl Node for Programs {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        self.0.append(&mut waiting());
        self.0.retain(|p| !p.inlet.is_over());
        for program in &mut self.0 {
            let Some(mut sound) = program.inlet.take().map_err(|e| e.to_string())? else { continue };
            // Squared: closer to how loudness is perceived.
            let volume = (program.volume.load(Ordering::Relaxed) as f32 / 100.0).powi(2);
            fade(&mut sound, std::mem::replace(&mut program.now, volume), volume);
            for (side, out) in block.outputs.iter_mut().enumerate() {
                out.iter_mut().zip(sound.iter().skip(side).step_by(2)).for_each(|(o, s)| *o += s);
            }
        }
        block.outputs.as_flattened_mut().iter_mut().for_each(|s| *s = soft_clip(*s));
        Ok(())
    }
}

/// Dropping it silences the capture, and then stops it: fields are dropped in this order.
struct Capture {
    _listener: events::Listener<SoundEvent>,
    _inner: Box<dyn Send>,
}

type OnFailed = Arc<dyn Fn(&Listen, String) + Send + Sync>;

/// Sound that is being captured for the [node], until it is dropped.
pub struct Listening {
    sound: Sound,
    /// With their volumes. `None` for what has failed: it is tried again once it was switched off.
    captures: BTreeMap<Listen, (Arc<AtomicU32>, Option<Capture>)>,
    on_failed: OnFailed,
}

impl Listening {
    /// Hears nothing until it is told [what](Self::set). `on_failed` runs on any thread, and gets
    /// what cannot be captured, or not any more.
    pub fn new(sound: Sound, on_failed: impl Fn(&Listen, String) + Send + Sync + 'static) -> Self {
        Self { sound, captures: BTreeMap::new(), on_failed: Arc::new(on_failed) }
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
        self.captures.retain(|sound, _| sounds.contains_key(sound));
        for (sound, percent) in sounds {
            if let Some((volume, _)) = self.captures.get(&sound) {
                volume.store(percent, Ordering::Relaxed);
                continue;
            }
            let volume = Arc::new(AtomicU32::new(percent));
            let capture = self.start(&sound, volume.clone()).map_err(|e| (self.on_failed)(&sound, e)).ok();
            self.captures.insert(sound, (volume, capture));
        }
    }

    fn start(&self, sound: &Listen, volume: Arc<AtomicU32>) -> Result<Capture, String> {
        let (on_failed, name) = (self.on_failed.clone(), sound.clone());
        let (mut ring, end) = RingBuffer::new(2 * SAMPLE_RATE as usize);
        let inlet = Inlet::new(end, SAMPLE_RATE, 2, BLOCK).map_err(|e| e.to_string())?;
        let on_event = move |event| match event {
            // Full if nobody hears it. Never a part, or left and right would change places.
            SoundEvent::Samples(samples) if ring.slots() < samples.len() => {}
            SoundEvent::Samples(samples) => samples.into_iter().for_each(|s| _ = ring.push(s)),
            SoundEvent::Ended(reason) => on_failed(&name, reason),
        };
        let listener = events::Listener::new(on_event);
        let inner = attempt(|| (self.sound.start)(sound.clone(), Sink(listener.events())))?;
        waiting().push(Program { inlet, volume, now: 0.0 });
        Ok(Capture { _listener: listener, _inner: inner })
    }
}
