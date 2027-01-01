use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use sleep_plugin::events::Events;
use sleep_plugin::sound::{self, Packet, Source, Work};

use crate::AudioError;
use crate::graph::{Graph, Track};
use crate::pipeline::{Health, Pipeline};

/// Everything happens once in this time.
const TICK: Duration = Duration::from_millis(10);
/// What is later than that is not made up for: the computer was asleep.
const LATE: Duration = Duration::from_millis(200);
/// The [`Worker::voices`] entry of the user.
const OWN: u64 = 0;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Settings {
    /// What happens to all sound.
    pub graph: Graph,
    /// How loud the tracks of people are, by their [notes](Graph::note). What is missing stays as it is.
    pub gains: HashMap<(i64, String), f32>,
    /// The microphone brings nothing. Whatever else the user sends goes on.
    pub muted: bool,
    pub deafened: bool,
    /// They get to know what the nodes do.
    pub watchers: Vec<Events<Arc<Work>>>,
    pub check: Option<Check>,
}

impl Settings {
    fn configure(&self, voice: &mut Voice) {
        match self.check.filter(|_| voice.person.is_none()) {
            Some(check) => voice.pipeline.configure(&self.graph.checked(check.as_other)),
            None => voice.pipeline.configure(&self.graph),
        }
    }
}

/// The user listens to themself. Nothing is sent in the meantime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Check {
    /// After the nodes on the way to the room. Otherwise after those of a received voice
    /// as well, as if somebody else spoke.
    pub as_other: bool,
    /// Otherwise it is only measured.
    pub hear: bool,
}

#[derive(Debug, Clone)]
pub enum AudioEvent {
    /// A packet to send from the exit with this id; `time` is on the 48 kHz media clock.
    Packet { exit: Arc<str>, time: u64, data: Arc<[u8]> },
    /// `None` is the local user.
    Speaking { source: Option<i64>, speaking: bool },
    /// A node stopped working; the signal now passes it by.
    NodeError(String),
    /// How all nodes are that run for anybody, whenever that changes.
    Nodes(BTreeMap<Arc<str>, Health>),
}

enum Control {
    Settings(Settings),
    Play(u64, Box<Voice>),
    Packet { id: u64, time: u64, data: Arc<[u8]> },
    Silence(u64),
    Stop,
}

/// Handle to the audio thread. Dropping it ends all nodes, soon.
pub struct AudioEngine {
    control: mpsc::Sender<Control>,
}

impl AudioEngine {
    /// `on_event` runs on the audio thread and must not block.
    pub fn start(settings: Settings, on_event: impl FnMut(AudioEvent) + Send + 'static) -> Result<Self, AudioError> {
        let (control, inbox) = mpsc::channel();
        std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || Worker::new(settings, Box::new(on_event)).run(&inbox))
            .map_err(AudioError::Thread)?;
        Ok(Self { control })
    }

    /// Without a thread: nothing happens but in the calls of [`Manual`].
    pub fn manual(settings: Settings, on_event: impl FnMut(AudioEvent) + Send + 'static) -> (Self, Manual) {
        let (control, inbox) = mpsc::channel();
        (Self { control }, Manual { worker: Worker::new(settings, Box::new(on_event)), inbox })
    }

    pub fn apply(&self, settings: Settings) {
        let _ = self.control.send(Control::Settings(settings));
    }

    /// Plays something that this `person` sends. Without a [note](Graph::note) it is their voice.
    pub fn player(&self, person: i64, note: String) -> Player {
        static NEXT: AtomicU64 = AtomicU64::new(OWN + 1);
        let player = Player { id: NEXT.fetch_add(1, Ordering::Relaxed), control: self.control.clone() };
        let _ = self.control.send(Control::Play(player.id, Box::new(Voice::new(Some(person), note))));
        player
    }
}

/// Stands in for the audio thread, see [`AudioEngine::manual`].
pub struct Manual {
    worker: Worker,
    inbox: mpsc::Receiver<Control>,
}

impl Manual {
    /// The next 10 ms.
    pub fn tick(&mut self) {
        self.wait(Duration::ZERO);
        self.worker.tick();
    }

    /// Gives all nodes time to load.
    pub fn wait(&mut self, patience: Duration) {
        self.inbox.try_iter().for_each(|control| self.worker.control(control));
        self.worker.voices.values_mut().for_each(|v| v.pipeline.wait(patience));
    }
}

/// Plays one track of somebody, until it is dropped.
pub struct Player {
    id: u64,
    control: mpsc::Sender<Control>,
}

impl Player {
    /// Queues a received packet.
    pub fn play(&self, time: u64, data: Arc<[u8]>) {
        let _ = self.control.send(Control::Packet { id: self.id, time, data });
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.control.send(Control::Silence(self.id));
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        let _ = self.control.send(Control::Stop);
    }
}

/// What the user sends, or one track of somebody else, with nodes of its own.
struct Voice {
    /// `None` is the user.
    person: Option<i64>,
    note: String,
    pipeline: Pipeline,
    /// Those that have come since the last tick.
    packets: Vec<Packet>,
    /// Blocks since there was a packet with a voice in it, or any at all from others.
    quiet: u32,
}

impl Voice {
    /// Without packets for longer, nobody speaks: 200 ms.
    const PAUSE: u32 = 20;
    /// Then it still goes through the nodes, for what they hold back: 1 s.
    const TAIL: u32 = 100;

    fn new(person: Option<i64>, note: String) -> Self {
        let (track, source) = match person {
            None => (Track::Microphone, Source::Microphone),
            Some(id) if note.is_empty() => (Track::People, Source::Person(id)),
            Some(id) => (Track::Streams, Source::Person(id)),
        };
        Self { person, note, pipeline: Pipeline::new(track, source), packets: vec![], quiet: Self::TAIL }
    }

    /// The next 10 ms.
    fn tick(&mut self, settings: &Settings, emit: &mut dyn FnMut(AudioEvent)) {
        let Settings { graph, gains, muted, deafened, check, .. } = settings;
        self.quiet = if self.packets.is_empty() { self.quiet.saturating_add(1) } else { 0 };
        let packets = std::mem::take(&mut self.packets);
        let hears = f32::from(!deafened);
        let mut failed = |e| emit(AudioEvent::NodeError(e));
        if let Some(person) = self.person {
            // Nodes get ready in there, so not only once there is something to hear.
            if self.quiet <= Self::TAIL || self.pipeline.is_loading() {
                let gain = gains.get(&(person, self.note.clone())).unwrap_or(&1.0);
                self.pipeline.process(&packets, false, hears * gain, failed);
            }
            return;
        }
        // Who checks themself hears that even if they are muted, or hear nobody else.
        let volume = check.map_or(hears, |c| f32::from(c.hear));
        let sent = self.pipeline.process(&[], *muted && check.is_none(), volume, &mut failed);
        for (exit, Packet { time, data }) in sent.into_iter().filter(|_| check.is_none()) {
            if graph.note(&exit).is_empty() {
                self.quiet = 0;
            }
            emit(AudioEvent::Packet { exit, time, data });
        }
    }
}

struct Worker {
    settings: Settings,
    emit: Box<dyn FnMut(AudioEvent) + Send>,
    /// By the ids of their players, and [`OWN`].
    voices: HashMap<u64, Voice>,
    /// Whose voice is heard now.
    speaking: HashSet<Option<i64>>,
    nodes: BTreeMap<Arc<str>, Health>,
}

impl Worker {
    fn new(settings: Settings, emit: Box<dyn FnMut(AudioEvent) + Send>) -> Self {
        let mut new = Self {
            settings: Settings::default(),
            emit,
            voices: [(OWN, Voice::new(None, String::new()))].into(),
            speaking: HashSet::new(),
            nodes: BTreeMap::new(),
        };
        new.control(Control::Settings(settings));
        new
    }

    fn run(mut self, inbox: &mpsc::Receiver<Control>) {
        let mut due = Instant::now();
        loop {
            let now = Instant::now();
            if now >= due {
                self.tick();
                due = if now > due + LATE { now } else { due } + TICK;
                continue;
            }
            match inbox.recv_timeout(due - now) {
                Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(control) => self.control(control),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn control(&mut self, control: Control) {
        match control {
            Control::Settings(mut new) => {
                new.graph.check_wires();
                self.settings = new;
                self.voices.values_mut().for_each(|v| self.settings.configure(v));
            }
            Control::Play(id, mut voice) => {
                self.settings.configure(&mut voice);
                self.voices.insert(id, *voice);
            }
            Control::Packet { id, time, data } => {
                if let Some(voice) = self.voices.get_mut(&id) {
                    voice.packets.push(Packet { time, data });
                }
            }
            Control::Silence(id) => drop(self.voices.remove(&id)),
            Control::Stop => {}
        }
    }

    /// The next 10 ms of everything.
    fn tick(&mut self) {
        self.settings.watchers.retain(Events::is_heard);
        let watched = !self.settings.watchers.is_empty();
        for voice in self.voices.values_mut() {
            voice.pipeline.ran = watched.then(Vec::new);
            voice.tick(&self.settings, &mut self.emit);
        }
        // Whoever has several exits speaks as long as one of them is heard.
        let heard = self.voices.values().filter(|v| v.quiet < Voice::PAUSE && v.pipeline.track != Track::Streams);
        let speaking: HashSet<_> = heard.map(|v| v.person).collect();
        for source in speaking.symmetric_difference(&self.speaking) {
            (self.emit)(AudioEvent::Speaking { source: *source, speaking: speaking.contains(source) });
        }
        self.speaking = speaking;
        self.tell_health();
        if watched {
            let voices = self.voices.iter_mut().filter_map(|(id, v)| {
                let nodes = v.pipeline.ran.take().filter(|nodes| !nodes.is_empty())?;
                Some(sound::Voice { id: *id, source: v.pipeline.source, speaks: v.note.is_empty(), nodes })
            });
            let work = Arc::new(Work { voices: voices.collect() });
            self.settings.watchers.iter().for_each(|w| w.send(work.clone()));
        }
    }

    /// Of a node that runs for several people, the worst counts.
    fn tell_health(&mut self) {
        let mut nodes = BTreeMap::new();
        for (id, health) in self.voices.values().flat_map(|v| v.pipeline.health()) {
            let worst = nodes.entry(id.clone()).or_insert(health);
            *worst = health.max(*worst);
        }
        if nodes != self.nodes {
            self.nodes.clone_from(&nodes);
            (self.emit)(AudioEvent::Nodes(nodes));
        }
    }
}
