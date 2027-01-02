//! The ends of the room, as nodes: an exit makes Opus packets of the sound that gets to it, and
//! those of the others become sound again, each through a jitter buffer.

mod jitter;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Instant;

use jitter::{JitterBuffer, Playout};
use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use sleep_plugin::sound::{
    Block, CHUNK, Codec, Control, Exit, Kind, MONO, MONO_OR_STEREO, Node, Packet, Param, Role, Route, SAMPLE_RATE,
    STEREO, Source, Track,
};
use sleep_plugin::{Client, Plugin, ui};
use tracing::debug;

/// 20 ms: one Opus packet.
const FRAME: usize = 2 * CHUNK;
/// Longest Opus packet: 120 ms.
const MAX_DECODED: usize = 5760;
const NORMAL: u32 = 100;
const MAX_VOLUME: u32 = 200;

/// When set, `Outgoing` loops encoded packets into this local player instead of the room.
static LOOPBACK: Mutex<Option<mpsc::Sender<Packet>>> = Mutex::new(None);
/// Current server and per-server, per-participant track volumes in percent (0..=200; missing = 100).
static VOLUMES: Mutex<(String, BTreeMap<(String, i64, String), u32>)> = Mutex::new((String::new(), BTreeMap::new()));

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn load_volumes(path: &Path) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let map = &mut lock(&VOLUMES).1;
    map.clear();
    for line in text.lines() {
        let mut p = line.split('\t');
        if let (Some(s), Some(Ok(u)), Some(n), Some(Ok(v))) =
            (p.next(), p.next().map(str::parse), p.next(), p.next().map(str::parse::<u32>))
            && v != NORMAL
        {
            map.insert((s.into(), u, n.into()), v.min(MAX_VOLUME));
        }
    }
}

fn save_volumes(path: &Path, map: &BTreeMap<(String, i64, String), u32>) {
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && std::fs::create_dir_all(dir).is_ok()
    {
        let c = |s: &str| s.replace(['\t', '\n', '\r'], " ");
        let body: String = map.iter().map(|((s, u, n), v)| format!("{}\t{u}\t{}\t{v}\n", c(s), c(n))).collect();
        let _ = std::fs::write(path, body);
    }
}

fn gain(user: i64, note: &str) -> f32 {
    let (server, map) = &*lock(&VOLUMES);
    let percent = map.get(&(server.clone(), user, note.to_owned())).copied().unwrap_or(NORMAL);
    (percent as f32 / NORMAL as f32).powi(2)
}

pub fn open(client: Client) -> Result<Box<dyn Plugin>, String> {
    load_volumes(&client.data().join("volumes.txt"));
    client.sound().offer(NODES);
    Ok(Box::new(Monitor(client)))
}

sleep_plugin::export!(open);

struct Monitor(Client);

impl Drop for Monitor {
    fn drop(&mut self) {
        *lock(&LOOPBACK) = None;
    }
}

impl Plugin for Monitor {
    fn view(&mut self) -> Vec<ui::Part> {
        let state = self.0.state();
        let mut parts = vec![];
        if state.graph {
            let active = lock(&LOOPBACK).is_some();
            let title = if active { "Закончить проверку" } else { "Проверить на себе" };
            let mut row = vec![ui::button("check", title).small()];
            if active {
                row.push(
                    ui::text("Вас не слышно в канале. Наденьте наушники, чтобы избежать обратной связи.")
                        .text_size(12.0),
                );
            }
            parts.push(ui::Part::before(ui::Region::Graph, ui::wrap(row).gap(8.0)));
        } else {
            *lock(&LOOPBACK) = None;
        }
        let mut volumes = lock(&VOLUMES);
        volumes.0.clone_from(&state.server);
        let Some(room) = state.room else { return parts };
        for person in &state.people {
            let Some(v) = person.voice.as_ref().filter(|v| v.room == room && Some(person.id) != state.me && !v.audio.is_empty()) else {
                continue;
            };
            let rows = v.audio.iter().flat_map(|note| {
                let p = volumes.1.get(&(state.server.clone(), person.id, note.clone())).copied().unwrap_or(NORMAL);
                [
                    ui::text(if note.is_empty() { "Голос" } else { note }).text_size(12.0).cut(),
                    ui::row([
                        ui::slider(format!("vol:{}:{note}", person.id), p as f32, (0.0, MAX_VOLUME as f32), 5.0).grow(),
                        ui::button(format!("rst:{}:{note}", person.id), format!("{p} %"))
                            .small()
                            .look(ui::Look::Plain)
                            .tooltip("Вернуть 100 %"),
                    ]),
                ]
            });
            parts.push(ui::Part::after(ui::Region::PersonMenu(person.id), ui::section("Громкость у вас", rows)));
        }
        parts
    }

    fn input(&mut self, id: &str, input: ui::Input) {
        if id == "check" && input == ui::Input::Click {
            let mut guard = lock(&LOOPBACK);
            *guard = if guard.is_some() { None } else { Some(self.0.sound().player("")) };
            return;
        }
        let (rest, percent) = match (id.strip_prefix("vol:"), id.strip_prefix("rst:"), input) {
            (Some(r), _, ui::Input::Value(v)) => (r, v.round().clamp(0.0, MAX_VOLUME as f32) as u32),
            (_, Some(r), ui::Input::Click) => (r, NORMAL),
            _ => return,
        };
        let Some((Ok(user), note)) = rest.split_once(':').map(|(u, n)| (u.parse(), n)) else { return };
        let key = (self.0.state().server.clone(), user, note.to_owned());
        let mut volumes = lock(&VOLUMES);
        if percent == NORMAL { volumes.1.remove(&key); } else { volumes.1.insert(key, percent); }
        save_volumes(&self.0.data().join("volumes.txt"), &volumes.1);
    }
}

const fn switch(id: &'static str, name: &'static str, initial: f32) -> Param {
    Param { id, name, initial, control: Control::Switch }
}

const VIEWERS: Param = switch("on_request", "Только зрителям", 0.0);
const PEOPLE: Kind = Kind {
    id: "people",
    name: "Собеседники",
    about: "Каждый отдельно",
    inputs: &[],
    outputs: MONO,
    params: &[],
    role: Role::Input(Track::People, Route::Play(0)),
    create: |_, source| Ok(Box::new(Incoming::new(source)?)),
};

pub const NODES: &[Kind] = &[
    PEOPLE,
    Kind {
        id: "streams",
        role: Role::Input(Track::Streams, Route::Play(1)),
        name: "Стримы",
        about: "Всё, что не голос: звук экрана, саундпад. Каждый отдельно",
        outputs: STEREO,
        ..PEOPLE
    },
    Kind {
        id: "out",
        role: Role::Exit(&Exit {
            codec: Codec::Opus,
            bitrate: 128_000,
            on_request: Some(VIEWERS),
            media: &[("voice", 0.0)],
        }),
        name: "Выход",
        about: "Отдельный звук в канал: у остальных для него своя громкость",
        inputs: MONO_OR_STEREO,
        outputs: &[],
        params: &[switch("voice", "Голос", 1.0), VIEWERS],
        create: |_, _| Ok(Box::new(Outgoing::new())),
    },
];

/// Keep the indicator lit across packet boundaries and brief pauses (200 ms).
#[derive(Default)]
struct Activity(u8);
impl Activity {
    fn tick(&mut self, packet: bool) -> bool {
        self.0 = if packet { 20 } else { self.0.saturating_sub(1) };
        self.0 > 0
    }
}

/// Collects blocks until they fill a packet.
struct Outgoing {
    /// Encode in mono for voice or stereo for other sounds.
    voice: bool,
    encoder: Result<Encoder, String>,
    /// Left and right in turn.
    frame: Vec<f32>,
    time: u64,
    /// One of the collected blocks is to be sent.
    active: bool,
    activity: Activity,
}

/// Transparent for speech in mono, or else for nearly everything in stereo.
fn encoder(voice: bool) -> opus::Result<Encoder> {
    let (application, signal, channels, bitrate) = match voice {
        true => (Application::Voip, Signal::Voice, Channels::Mono, 48_000),
        false => (Application::Audio, Signal::Music, Channels::Stereo, 128_000),
    };
    let mut new = Encoder::new(SAMPLE_RATE, Channels::Stereo, application)?;
    new.set_force_channels(Some(channels))?;
    new.set_bitrate(Bitrate::Bits(bitrate))?;
    new.set_signal(signal)?;
    // In-band FEC lets the receiver rebuild a lost packet from the next.
    new.set_inband_fec(true)?;
    new.set_packet_loss_perc(5)?;
    Ok(new)
}

impl Outgoing {
    fn new() -> Self {
        // An exit that is wired up again goes on where it was: its track is still the same.
        static START: LazyLock<Instant> = LazyLock::new(Instant::now);
        Self {
            voice: false,
            encoder: Err("не настроен".into()),
            frame: vec![],
            time: START.elapsed().as_millis() as u64 * u64::from(SAMPLE_RATE / 1000),
            active: false,
            activity: Activity::default(),
        }
    }
}

impl Node for Outgoing {
    fn configure(&mut self, values: &[f32]) {
        let voice = values[0] != 0.0;
        if self.encoder.is_err() || self.voice != voice {
            self.voice = voice;
            self.encoder = encoder(voice).map_err(|e| e.to_string());
        }
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let [mono, left, right] = block.inputs else { return Err("нет входа".into()) };
        let sounds = block.inputs.as_flattened().iter().any(|s| *s != 0.0);
        self.active |= sounds;
        self.frame.extend((0..CHUNK).flat_map(|i| [left[i], right[i]].map(|s| mono[i] + s)));
        let loop_to = lock(&LOOPBACK).clone();
        block.speaking = loop_to.is_none() && self.activity.tick(self.frame.len() >= 2 * FRAME && self.active);
        if self.frame.len() < 2 * FRAME {
            return Ok(());
        }
        if std::mem::take(&mut self.active) {
            let data = self.encoder.as_mut().map_err(|e| e.clone())?.encode_vec_float(&self.frame, 1275);
            let packet = Packet { time: self.time, data: data.map_err(|e| e.to_string())?.into() };
            match loop_to {
                Some(player) => {
                    if player.send(packet).is_err() {
                        *lock(&LOOPBACK) = None;
                    }
                }
                None => block.packets.push(packet),
            }
        }
        self.frame.clear();
        // The clock runs through silence, so receivers see pauses as pauses.
        self.time += FRAME as u64;
        Ok(())
    }
}

/// One track of somebody.
struct Incoming {
    source: Source,
    activity: Activity,
    jitter: JitterBuffer,
    decoder: Decoder,
    /// Decoded, but not played yet: left and right in turn.
    pcm: Vec<f32>,
}

impl Incoming {
    fn new(source: Source) -> Result<Self, String> {
        let decoder = Decoder::new(SAMPLE_RATE, Channels::Stereo).map_err(|e| e.to_string())?;
        Ok(Self { source, activity: Activity::default(), jitter: JitterBuffer::default(), decoder, pcm: vec![] })
    }
}

impl Node for Incoming {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        block.speaking = self.activity.tick(!block.packets.is_empty());
        block.packets.drain(..).for_each(|p| self.jitter.push(p.time, p.data));
        if self.pcm.is_empty() {
            let mut buf = [0.0f32; MAX_DECODED * 2];
            let decoded = match self.jitter.pop() {
                Playout::Packet(data) => self.decoder.decode_float(&data, &mut buf, false),
                Playout::Lost(Some(next)) => self.decoder.decode_float(&next, &mut buf[..FRAME * 2], true),
                // Empty input asks the decoder for packet loss concealment.
                Playout::Lost(None) => self.decoder.decode_float(&[], &mut buf[..FRAME * 2], false),
                Playout::Silence => Ok(FRAME),
            };
            let frames = decoded.unwrap_or_else(|e| {
                debug!("opus decode: {e}");
                FRAME
            });
            // Others may send packets that are no whole blocks.
            self.pcm.extend(&buf[..frames.next_multiple_of(CHUNK) * 2]);
        }
        let scale = match self.source {
            Source::Person(id) => gain(id, block.note),
            _ => 1.0,
        };
        for (i, both) in self.pcm.drain(..2 * CHUNK).as_slice().chunks(2).enumerate() {
            block.outputs.iter_mut().zip(both).for_each(|(side, s)| side[i] = *s * scale);
        }
        Ok(())
    }
}
