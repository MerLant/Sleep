//! The whole engine without devices, and nodes like those of a plugin.

// Every test file uses a part of it.
#![allow(dead_code)]

use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use opus::{Channels, Decoder};
use sleep_media_audio::graph::{Graph, Port, SOUNDS, SPEAKERS, Slot, Track, VOICE, Wire};
use sleep_media_audio::{AudioEngine, AudioEvent, Check, Health, Manual, Meters, Settings, add_nodes};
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
    let end = if track == MIC { VOICE } else { SPEAKERS };
    let mut new = Graph::plain();
    for slot in nodes {
        let id = slot.id.clone();
        let brings = slot.extension().is_some_and(|e| e.inputs.is_empty());
        new.nodes.push(slot);
        if brings {
            new.wires.push(Wire::between(&id, SOUNDS));
            continue;
        }
        let ways = |w: &&Wire| w.to == Port::new(end, 0) && new.after([track.source()]).contains(&&*w.from.node);
        let last = new.wires.iter().find(ways).unwrap().clone();
        new.put_into(&id, &last);
    }
    new
}

// ---- the engine ----

pub struct Studio {
    pub engine: AudioEngine,
    pub devices: Manual,
    settings: Settings,
    events: Receiver<AudioEvent>,
}

/// Everything is sent, speech or not.
pub fn always(graph: Graph) -> Settings {
    Settings { graph, only_speech: false, ..Settings::default() }
}

impl Studio {
    pub fn new(settings: Settings) -> Self {
        Self::at((48_000, 48_000), settings)
    }

    /// With devices at these rates.
    pub fn at(rates: (u32, u32), settings: Settings) -> Self {
        let (tx, events) = mpsc::channel();
        let (engine, devices) = AudioEngine::manual(settings.clone(), rates, move |e| drop(tx.send(e))).unwrap();
        Self { engine, devices, settings, events }
    }

    /// One whose nodes have been made.
    pub fn ready(settings: Settings) -> Self {
        let mut new = Self::new(settings);
        new.wait_for_nodes();
        new
    }

    pub fn change(&mut self, change: impl FnOnce(&mut Settings)) {
        change(&mut self.settings);
        self.engine.apply(self.settings.clone());
    }

    /// Plugins make theirs on a thread of its own. Needs an even number of blocks, so that the
    /// next one begins a packet.
    pub fn wait_for_nodes(&mut self) {
        let metered = self.settings.metered;
        self.change(|s| s.metered = true);
        for _ in 0..1000 {
            let meters = self.meters();
            if meters.nodes.iter().all(|n| n.health != Health::Loading) {
                self.change(|s| s.metered = metered);
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("the nodes are never ready");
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

    /// Packets of the voice, and of the sounds beside it.
    pub fn packets(&self) -> [Vec<Packet>; 2] {
        let mut packets = [vec![], vec![]];
        for event in self.events() {
            match event {
                AudioEvent::Packet { time, data } => packets[0].push((time, data)),
                AudioEvent::Sounds { time, data } => packets[1].push((time, data)),
                _ => {}
            }
        }
        packets
    }

    pub fn message(&self, node: &str, message: &'static str) {
        self.engine.nodes().message(node.into(), Box::new(message));
    }

    /// The next 10 ms for the speakers.
    pub fn play(&mut self) -> Vec<[f32; 2]> {
        self.devices.play().unwrap()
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
        const LATE: usize = 5;
        self.change(|s| s.check = Some(Check { as_other: false, hear: true }));
        let mut out = vec![];
        for chunk in input.chunks(CHUNK).chain([&SILENCE[..]; LATE]) {
            self.devices.record(chunk);
            out.extend(self.play_mono());
        }
        self.change(|s| s.check = None);
        assert!(out[..LATE * CHUNK].iter().all(|s| *s == 0.0));
        out.split_off(LATE * CHUNK)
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
    let [voice, _] = sender.packets();
    assert_eq!(voice.len(), packets);
    voice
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
