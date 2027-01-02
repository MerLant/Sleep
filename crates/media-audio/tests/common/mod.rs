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
use sleep_media_audio::graph::{Graph, Port, Slot, Track, Wire};
use sleep_media_audio::{AudioEngine, AudioEvent, Manual, Player, Settings, add_nodes};
use sleep_plugin::sound::{Block, CHUNK, Control, Kind, MONO_OR_STEREO, Node, Param, Source};
use sleep_plugin::sound::{Role, Route};

pub const MICROPHONE: &str = "in";
pub const ROOM: &str = "out";
pub const SPEAKERS: &str = "speakers";
pub const PEOPLE: &str = "people";
pub const STREAMS: &str = "streams";
pub const VOICE: &str = "voice";
pub const ON_REQUEST: &str = "on_request";

pub fn preset(g: &mut Graph, extra: &[&Kind]) {
    install();
    let mut kinds: Vec<_> = NODES.iter().chain(sleep_plugin_channel::NODES).collect();
    kinds.extend_from_slice(extra);
    g.install(&kinds);
}
pub fn direct() -> Graph {
    let mut g = Graph::default();
    preset(&mut g, &[]);
    g
}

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
/// Subtracts `block.played` from its input, simulating an echo canceller.
pub const ECHO: &str = "echo";
/// Cannot be made.
pub const REFUSED: &str = "refused";
/// Like [`BROKEN`], but it is made only when [`SLOW_MAY_START`] says so.
pub const SLOW: &str = "slow";

/// It is told by [`beep`], with a text like `440-50`: 50 blocks of a 440 Hz tone. 0 Hz gives a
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

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        if let Some((hz, blocks)) = BEEP.take().and_then(|text| text.split_once('-')) {
            (self.hz, self.left, self.phase) = (hz.parse().unwrap(), blocks.parse().unwrap(), 0);
        }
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
    static BEEP: Cell<Option<&'static str>> = const { Cell::new(None) };
    static PLAYED: RefCell<[[f32; CHUNK]; 2]> = const { RefCell::new([SILENCE; 2]) };
}

pub fn beep(text: &'static str) {
    BEEP.set(Some(text));
}

fn microphone(block: &mut Block<'_>) -> Result<(), String> {
    block.outputs[0] = SAID.get();
    Ok(())
}

fn speakers(block: &mut Block<'_>) -> Result<(), String> {
    let [mono, left, right] = block.inputs else { panic!("three inputs") };
    PLAYED.with_borrow_mut(|sides| {
        for (side, own) in sides.iter_mut().zip([left, right]) {
            side.iter_mut().zip(own.iter().zip(mono)).for_each(|(s, (o, m))| *s += (o + m) * block.volume);
        }
    });
    for i in 0..CHUNK {
        block.played[i] = (mono[i] + f32::midpoint(left[i], right[i])) * block.volume;
    }
    Ok(())
}

fn echo(block: &mut Block<'_>) -> Result<(), String> {
    for (o, (i, p)) in block.outputs[0].iter_mut().zip(block.inputs[0].iter().zip(block.played)) {
        *o = i - p;
    }
    Ok(())
}

fn broken(block: &mut Block<'_>) -> Result<(), String> {
    block.outputs[0] = [9.0; CHUNK];
    Err("сломался".into())
}

pub static SLOW_MAY_START: Mutex<Option<Receiver<()>>> = Mutex::new(None);

const fn percent(id: &'static str, max: f32) -> Param {
    Param { id, name: "", initial: 50.0, control: Control::Range { min: 0.0, max, step: 1.0, unit: "" } }
}

pub const PLAIN: Kind = Kind::mono("", |_, _| Err("никак".into()));

fn gain(block: &mut Block<'_>) -> Result<(), String> {
    for sample in block.through() {
        *sample *= 0.5;
    }
    Ok(())
}
static NODES: &[Kind] = &[
    Kind { id: "gain", params: &[percent("strength", 100.0)], create: |_, _| Ok(Box::new(gain)), ..PLAIN },
    Kind { id: "half", create: |_, _| Ok(Box::new(gain)), ..PLAIN },
    Kind {
        id: MICROPHONE,
        role: Role::Input(Track::Microphone, Route::Send(0)),
        inputs: &[],
        create: |_, _| Ok(Box::new(microphone)),
        ..PLAIN
    },
    Kind {
        id: SPEAKERS,
        role: Role::Playback,
        inputs: MONO_OR_STEREO,
        outputs: &[],
        create: |_, _| Ok(Box::new(speakers)),
        ..PLAIN
    },
    Kind {
        id: BEEPER,
        name: "Пищалка",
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
    Kind { id: BROKEN, create: |_, _| Ok(Box::new(broken)), ..PLAIN },
    Kind { id: ECHO, create: |_, _| Ok(Box::new(echo)), ..PLAIN },
    Kind { id: REFUSED, ..PLAIN },
    Kind {
        id: SLOW,
        create: |_, _| {
            SLOW_MAY_START.lock().unwrap().take().unwrap().recv().unwrap();
            Ok(Box::new(broken))
        },
        ..PLAIN
    },
];

pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for (plugin, nodes) in [("test", NODES), ("channel", sleep_plugin_channel::NODES)] {
            add_nodes(plugin, nodes, |kind, source| (kind.create)(Path::new("/test"), source)).unwrap();
        }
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
    let mut new = direct();
    for slot in nodes {
        let id = slot.id.clone();
        let brings = slot.extension().is_some_and(|e| e.inputs.is_empty());
        new.nodes.push(slot);
        if brings {
            new.wires.push(Wire::between(&id, ROOM));
            continue;
        }
        let ways = |w: &&Wire| {
            w.to == Port::new(end, 0)
                && new
                    .after([match track {
                        Track::Microphone => MICROPHONE,
                        Track::People => PEOPLE,
                        Track::Streams => STREAMS,
                    }])
                    .contains(&&*w.from.node)
        };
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

/// Use stereo for all exits.
pub fn always(mut graph: Graph) -> Settings {
    for exit in graph.nodes.iter_mut().filter(|s| s.kind() == ROOM) {
        exit.values.insert(VOICE.into(), 0.0);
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

    pub fn add(&mut self, person: i64, note: &str) -> Player {
        let player = self.engine.player(person, note.into());
        self.devices.wait();
        player
    }

    /// Of the only exit of this person.
    pub fn player(&mut self, person: i64) -> &Player {
        if !self.players.contains_key(&person) {
            let new = self.add(person, "");
            self.players.insert(person, new);
        }
        &self.players[&person]
    }

    pub fn remove(&mut self, person: i64) {
        self.players.remove(&person);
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

    /// What the nodes of the user make of this, routed straight to speakers without a codec.
    pub fn through(&mut self, input: &[f32]) -> Vec<f32> {
        let saved = self.settings.graph.clone();
        self.change(|s| {
            let feeds: Vec<_> = s.graph.wires.iter().filter(|w| w.to.node == ROOM).map(|w| w.from.clone()).collect();
            for from in feeds {
                let _ = s.graph.connect(Wire::new(from, Port::new(SPEAKERS, 0)));
            }
            s.graph.nodes.retain(|n| n.kind() != ROOM);
        });
        self.devices.played.clear();
        let mut out = vec![];
        for chunk in input.chunks(CHUNK) {
            self.devices.record(chunk);
            out.extend(self.play_mono());
        }
        self.change(|s| s.graph = saved);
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
    let mut sender = Studio::new(always(direct()));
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
