//! The whole engine without its thread, and nodes like those of plugins, also instead of the
//! microphone and the speakers.

// Every test file uses a part of it.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use opus::{Channels, Decoder};
use sleep_media_audio::graph::{Graph, MICROPHONE, Port, ROOM, SPEAKERS, Slot, Track, Wire};
use sleep_media_audio::{AudioEngine, AudioEvent, Check, Manual, Meters, ONLY_SPEECH, Player, Settings, add_nodes};
use sleep_plugin::sound::{Block, CHUNK, Control, Event, Kind, MONO, Node, Param, Source};

/// 20 ms: one packet.
pub const FRAME: usize = 2 * CHUNK;
pub const SILENCE: [f32; CHUNK] = [0.0; CHUNK];
pub const MIC: Track = Track::Microphone;

pub type Packet = (u64, Arc<[u8]>);

// ---- nodes ----

/// Plays tones, and has no input.
pub const BEEPER: &str = "beeper";
/// Adds twice its second input to its first one.
pub const MIXER: &str = "mixer";
/// Has no output, see [`heard_by`].
pub const LISTENER: &str = "listener";
/// Fails at the first block, and leaves noise behind.
pub const BROKEN: &str = "broken";
/// Cannot be made.
pub const REFUSED: &str = "refused";
/// Like [`BROKEN`], but it is made only when [`SLOW_MAY_START`] says so.
pub const SLOW: &str = "slow";

/// A message is a text like `440-50`: 50 blocks of a 440 Hz tone. 0 Hz gives a
/// constant signal.
#[derive(Default)]
struct Beeper {
    hz: f32,
    left: usize,
    phase: usize,
    level: f32,
}

impl Node for Beeper {
    fn configure(&mut self, values: &[f32]) {
        self.level = values[0] / 100.0;
    }

    fn event(&mut self, event: Event) {
        self.left = 0;
        if let Event::Message(message) = event {
            let name = *message.downcast::<&str>().unwrap();
            let (hz, blocks) = name.split_once('-').unwrap();
            (self.hz, self.left, self.phase) = (hz.parse().unwrap(), blocks.parse().unwrap(), 0);
        }
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        if self.left == 0 {
            return Ok(());
        }
        self.left -= 1;
        for (n, s) in block.outputs[0].iter_mut().enumerate() {
            let turn = (self.phase + n) as f32 * self.hz / 48_000.0 * std::f32::consts::TAU;
            *s = if self.hz == 0.0 { self.level } else { turn.sin() * self.level };
        }
        self.phase += CHUNK;
        Ok(())
    }
}

struct Mixer;

impl Node for Mixer {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let side = block.inputs[1];
        block.through().iter_mut().zip(side).for_each(|(s, o)| *s += 2.0 * o);
        Ok(())
    }
}

/// What a listener has heard of a source.
#[derive(Debug, Clone, Copy)]
pub struct Heard {
    pub source: Source,
    /// The loudest sample of the last block.
    pub peak: f32,
    pub blocks: usize,
}

/// By the marks of the listeners.
static HEARD: Mutex<Vec<(u32, Heard)>> = Mutex::new(vec![]);

/// By all listeners with this mark, which should belong to one test only.
pub fn heard_by(mark: u32) -> Vec<Heard> {
    HEARD.lock().unwrap().iter().filter(|(m, _)| *m == mark).map(|(_, heard)| *heard).collect()
}

/// Whom it hears, and where in [`HEARD`] that is.
struct Listener(Source, Option<usize>);

impl Node for Listener {
    fn configure(&mut self, values: &[f32]) {
        // More than once if the settings are applied again.
        self.1.get_or_insert_with(|| {
            let mut all = HEARD.lock().unwrap();
            all.push((values[0] as u32, Heard { source: self.0, peak: 0.0, blocks: 0 }));
            all.len() - 1
        });
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let mut all = HEARD.lock().unwrap();
        let (_, own) = &mut all[self.1.unwrap()];
        own.peak = peak(&block.inputs[0]);
        own.blocks += 1;
        Ok(())
    }
}

thread_local! {
    /// What the microphone hears in this tick, and what the speakers play. Every test has a
    /// thread of its own.
    static SAID: Cell<[f32; CHUNK]> = const { Cell::new(SILENCE) };
    static PLAYED: RefCell<[[f32; CHUNK]; 2]> = const { RefCell::new([SILENCE; 2]) };
}

struct Microphone;

impl Node for Microphone {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        block.outputs[0] = SAID.get();
        Ok(())
    }
}

struct Speakers;

impl Node for Speakers {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let [mono, left, right] = block.inputs else { panic!("three inputs") };
        PLAYED.with_borrow_mut(|sides| {
            for (side, own) in sides.iter_mut().zip([left, right]) {
                side.iter_mut().zip(own.iter().zip(mono)).for_each(|(s, (o, m))| *s += (o + m) * block.volume);
            }
        });
        Ok(())
    }
}

struct Broken;

impl Node for Broken {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        block.outputs[0] = [9.0; CHUNK];
        Err("сломался".into())
    }
}

pub static SLOW_MAY_START: Mutex<Option<Receiver<()>>> = Mutex::new(None);

const fn percent(id: &'static str, max: f32) -> Param {
    Param { id, name: "", initial: 50.0, control: Control::Range { min: 0.0, max, step: 1.0, unit: "" } }
}

const PLAIN: Kind =
    Kind {
        id: "", name: "", about: "", inputs: MONO, outputs: MONO, params: &[], create: |_, _| Err("никак".into())
    };

static NODES: &[Kind] = &[
    Kind { id: MICROPHONE, inputs: &[], create: |_, _| Ok(Box::new(Microphone)), ..PLAIN },
    Kind {
        id: SPEAKERS, inputs: &["моно", "Л", "П"], outputs: &[], create: |_, _| Ok(Box::new(Speakers)), ..PLAIN
    },
    Kind {
        id: BEEPER,
        inputs: &[],
        params: &[percent("level", 100.0)],
        create: |_, _| Ok(Box::<Beeper>::default()),
        ..PLAIN
    },
    Kind { id: MIXER, inputs: &["голос", "второй"], create: |_, _| Ok(Box::new(Mixer)), ..PLAIN },
    Kind {
        id: LISTENER,
        outputs: &[],
        params: &[percent("mark", 1000.0)],
        create: |_, source| Ok(Box::new(Listener(source, None))),
        ..PLAIN
    },
    Kind { id: BROKEN, create: |_, _| Ok(Box::new(Broken)), ..PLAIN },
    Kind { id: REFUSED, ..PLAIN },
    Kind {
        id: SLOW,
        create: |_, _| {
            SLOW_MAY_START.lock().unwrap().take().unwrap().recv().unwrap();
            Ok(Box::new(Broken))
        },
        ..PLAIN
    },
];

pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        add_nodes("test", NODES, |kind, source| (kind.create)(Path::new("/test"), source)).unwrap();
    });
}

/// Switched on, with its defaults.
pub fn slot(id: &str) -> Slot {
    install();
    Slot { id: id.into(), of: None, on: true, values: Default::default() }
}

/// Its level in percent.
pub fn beeper(level: f32) -> Slot {
    Slot { values: [("level".into(), level)].into(), ..slot(BEEPER) }
}

pub fn listener(mark: u32) -> Slot {
    Slot { values: [("mark".into(), mark as f32)].into(), ..slot(LISTENER) }
}

pub fn wire(text: &str) -> Wire {
    Wire::try_from(text.to_owned()).unwrap()
}

/// These nodes one after the other on the way of a track. Those without an input stand
/// beside it.
pub fn chain(track: Track, nodes: impl IntoIterator<Item = Slot>) -> Graph {
    let end = if track == MIC { ROOM } else { SPEAKERS };
    let mut new = Graph::plain();
    for slot in nodes {
        let id = slot.id.clone();
        let brings = slot.extension().is_some_and(|e| e.inputs.is_empty());
        new.nodes.push(slot);
        if brings {
            new.wires.push(Wire::between(&id, ROOM));
            continue;
        }
        let ways = |w: &&Wire| w.to == Port::new(end, 0) && new.after([track.source()]).contains(&&*w.from.node);
        let last = new.wires.iter().find(ways).unwrap().clone();
        new.put_into(&id, &last);
    }
    new
}

// ---- the engine ----

/// Every 10 ms that are recorded are played as well, and the other way round.
pub struct Devices {
    manual: Manual,
    played: VecDeque<[[f32; CHUNK]; 2]>,
}

impl Devices {
    fn tick(&mut self, said: &[f32; CHUNK]) {
        SAID.set(*said);
        PLAYED.set([SILENCE; 2]);
        self.manual.tick();
        self.played.push_back(PLAYED.replace([SILENCE; 2]));
    }

    /// Whole blocks from the microphone.
    pub fn record(&mut self, samples: &[f32]) {
        let (blocks, []) = samples.as_chunks::<CHUNK>() else { panic!("not whole blocks") };
        blocks.iter().for_each(|block| self.tick(block));
    }

    /// The next 10 ms for the speakers: what has not been taken yet, or something new.
    pub fn play(&mut self) -> Vec<[f32; 2]> {
        if self.played.is_empty() {
            self.tick(&SILENCE);
        }
        let [left, right] = self.played.pop_front().unwrap();
        left.into_iter().zip(right).map(|(l, r)| [l, r]).collect()
    }

    /// Plugins make their nodes on threads of their own.
    fn wait(&mut self) {
        self.manual.wait(Duration::from_millis(50));
    }
}

pub struct Studio {
    pub engine: AudioEngine,
    pub devices: Devices,
    settings: Settings,
    events: Receiver<AudioEvent>,
    pub players: HashMap<i64, Player>,
}

/// Everything is sent, speech or not.
pub fn always(mut graph: Graph) -> Settings {
    for exit in graph.nodes.iter_mut().filter(|s| s.kind() == ROOM) {
        exit.values.insert(ONLY_SPEECH.id.into(), 0.0);
    }
    Settings { graph, ..Settings::default() }
}

impl Studio {
    pub fn new(settings: Settings) -> Self {
        install();
        let (tx, events) = mpsc::channel();
        let (engine, manual) = AudioEngine::manual(settings.clone(), move |e| drop(tx.send(e)));
        let mut devices = Devices { manual, played: VecDeque::new() };
        devices.wait();
        Self { engine, devices, settings, events, players: HashMap::new() }
    }

    pub fn change(&mut self, change: impl FnOnce(&mut Settings)) {
        change(&mut self.settings);
        self.engine.apply(self.settings.clone());
        self.devices.wait();
    }

    /// Of the next 100 ms on the user's side, in silence.
    pub fn meters(&mut self) -> Meters {
        (0..10).for_each(|_| self.devices.record(&SILENCE));
        let meters = self.events().into_iter().rev().find_map(|e| match e {
            AudioEvent::Meters(meters) if meters.track == MIC => Some(meters),
            _ => None,
        });
        meters.expect("meters ten times a second")
    }

    pub fn events(&self) -> Vec<AudioEvent> {
        self.events.try_iter().collect()
    }

    /// Of all exits.
    pub fn packets(&self) -> Vec<Packet> {
        self.packets_by_exit().into_iter().map(|(_, packet)| packet).collect()
    }

    pub fn packets_by_exit(&self) -> Vec<(Arc<str>, Packet)> {
        let of = |e| if let AudioEvent::Packet { exit, time, data } = e { Some((exit, (time, data))) } else { None };
        self.events().into_iter().filter_map(of).collect()
    }

    pub fn add(&mut self, track: Track, person: i64, note: Option<&str>) -> Player {
        let player = self.engine.player(track, person, note.map(Into::into)).unwrap();
        self.devices.wait();
        player
    }

    /// Of the only exit of this person.
    pub fn player(&mut self, person: i64) -> &Player {
        if !self.players.contains_key(&person) {
            let new = self.add(Track::People, person, None);
            self.players.insert(person, new);
        }
        &self.players[&person]
    }

    /// For a sound that is no voice.
    pub fn stream(&mut self) -> Player {
        self.add(Track::Streams, 1, None)
    }

    pub fn remove(&mut self, person: i64) {
        self.players.remove(&person);
    }

    pub fn message(&self, node: &str, message: &'static str) {
        self.engine.message(node.into(), Box::new(message));
    }

    /// The next 10 ms for the speakers.
    pub fn play(&mut self) -> Vec<[f32; 2]> {
        self.devices.play()
    }

    /// The same for one that plays the same on both sides.
    pub fn play_mono(&mut self) -> Vec<f32> {
        let played = self.play();
        assert!(played.iter().all(|[left, right]| left == right));
        played.iter().map(|[left, _]| *left).collect()
    }

    /// What the nodes of the user make of this, as the user hears it when they check
    /// themself: the same samples, without a codec.
    pub fn through(&mut self, input: &[f32]) -> Vec<f32> {
        self.change(|s| s.check = Some(Check { as_other: false, hear: true }));
        self.devices.played.clear();
        let mut out = vec![];
        for chunk in input.chunks(CHUNK) {
            self.devices.record(chunk);
            out.extend(self.play_mono());
        }
        self.change(|s| s.check = None);
        out
    }
}

// ---- sound ----

pub fn tone(hz: f32, level: f32, samples: usize) -> Vec<f32> {
    tone_at(48_000, hz, level, samples)
}

pub fn tone_at(rate: u32, hz: f32, level: f32, samples: usize) -> Vec<f32> {
    let turn = |n: usize| (n as f64 * f64::from(hz) / f64::from(rate)).fract() as f32 * std::f32::consts::TAU;
    (0..samples).map(|n| turn(n).sin() * level).collect()
}

pub fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0, |m, s| m.max(s.abs()))
}

pub fn rms(samples: &[f32]) -> f32 {
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

pub fn pitch(rate: u32, samples: &[f32]) -> f32 {
    let crossings = samples.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count() as f32;
    crossings * rate as f32 / samples.len() as f32
}

/// A tone as somebody else would send it.
pub fn spoken(hz: f32, level: f32, packets: usize) -> Vec<Packet> {
    let mut sender = Studio::new(always(Graph::plain()));
    sender.devices.record(&tone(hz, level, packets * FRAME));
    let sent = sender.packets();
    assert_eq!(sent.len(), packets);
    sent
}

pub fn decoded<'a>(packets: impl IntoIterator<Item = &'a Packet>) -> Vec<f32> {
    let mut decoder = Decoder::new(48_000, Channels::Mono).unwrap();
    let mut decode = |(_, data): &Packet| {
        let mut pcm = [0.0; FRAME];
        assert_eq!(decoder.decode_float(data, &mut pcm, false).unwrap(), FRAME);
        pcm
    };
    packets.into_iter().flat_map(&mut decode).collect()
}
