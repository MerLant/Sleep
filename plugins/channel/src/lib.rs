//! The ends of the room, as nodes: an exit makes Opus packets of the sound that gets to it and
//! publishes them over WebRTC; incoming audio tracks are received over WebRTC, decoded through a
//! jitter buffer, and fed into the audio graph.

mod jitter;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Instant;

use jitter::{JitterBuffer, Playout};
use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use sleep_audio_common::{
    AudioUi, Block, CHUNK, Control, Exit, ExitInfo, GraphClient, Kind, MONO, MONO_OR_STEREO, Node, Param, Role, Route,
    SAMPLE_RATE, STEREO, Source, Track, VoiceGuard,
};
use sleep_plugin::ext::Provided;
use sleep_plugin::stream::{Codec, Incoming as StreamIn, Outgoing as StreamOut, Publish, Received};
use sleep_plugin::{Client, Plugin, ui};
use tracing::debug;

/// 20 ms: one Opus packet.
const FRAME: usize = 2 * CHUNK;
/// Longest Opus packet: 120 ms.
const MAX_DECODED: usize = 5760;
const NORMAL: u32 = 100;
const MAX_VOLUME: u32 = 200;

type RawPacket = (u64, Arc<[u8]>);

static CLIENT: Mutex<Option<Client>> = Mutex::new(None);
/// Active published WebRTC tracks by exit slot id.
static EXITS: LazyLock<Mutex<HashMap<String, (ExitInfo, StreamOut)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// Incoming packet queues waiting to be claimed by newly created `Incoming` nodes.
static INBOXES: LazyLock<Mutex<HashMap<Source, (String, mpsc::Receiver<RawPacket>)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// When set, `Outgoing` loops encoded packets into this local sender instead of the room.
static LOOPBACK: Mutex<Option<(mpsc::Sender<RawPacket>, VoiceGuard)>> = Mutex::new(None);
/// Current server and per-server, per-participant track volumes in percent (0..=200; missing = 100).
static VOLUMES: Mutex<(String, BTreeMap<(String, i64, String), u32>)> = Mutex::new((String::new(), BTreeMap::new()));

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn next_key() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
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
    *lock(&CLIENT) = Some(client.clone());
    let offered = sleep_audio_common::offer(&client, NODES);
    let graph = GraphClient::connect(&client);
    Ok(Box::new(Monitor { client, graph, _offered: offered, room: None, receiving: HashMap::new(), ui_shown: false }))
}

sleep_plugin::export!(open);

struct ActiveIncoming {
    note: String,
    _stream: StreamIn,
    _voice: VoiceGuard,
}

struct Monitor {
    client: Client,
    graph: GraphClient,
    _offered: Provided,
    room: Option<i64>,
    receiving: HashMap<(i64, String), ActiveIncoming>,
    ui_shown: bool,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        *lock(&LOOPBACK) = None;
        lock(&EXITS).clear();
        lock(&INBOXES).clear();
        self.receiving.clear();
        self.graph.clear_ui("channel");
    }
}

impl Monitor {
    fn sync_exits(&mut self, room: Option<i64>, connected: bool) {
        if !connected {
            lock(&EXITS).clear();
            return;
        }
        let Some(room) = room else {
            lock(&EXITS).clear();
            return;
        };
        let wanted = self.graph.exits();
        let mut exits = lock(&EXITS);
        exits.retain(|id, (info, out)| !out.is_over() && wanted.iter().any(|w| w.id == *id && w == info));
        for info in wanted {
            if exits.contains_key(&info.id) {
                continue;
            }
            let out = self.client.stream().publish(Publish {
                room,
                name: info.id.clone(),
                codec: Codec::Opus,
                on_request: info.on_request,
                group: info.group.clone(),
                note: info.note.clone(),
                confirm_leave: None,
            });
            exits.insert(info.id.clone(), (info, out));
        }
    }

    fn sync_incoming(&mut self, state: &sleep_plugin::state::State) {
        let Some(room) = state.room.filter(|_| state.connected) else {
            self.receiving.clear();
            self.room = None;
            return;
        };
        if self.room != Some(room) {
            self.receiving.clear();
            self.room = Some(room);
        }
        // Groups of video tracks we are currently watching, per sender.
        let mut watched_groups: HashMap<i64, BTreeSet<&str>> = HashMap::new();
        for (user, track_name) in &state.receiving {
            if let Some(person) = state.people.iter().find(|p| p.id == *user)
                && let Some(voice) = &person.voice
                && let Some(track) = voice.tracks.iter().find(|t| t.name == *track_name && t.codec.is_video())
                && let Some(group) = track.group.as_deref()
            {
                watched_groups.entry(*user).or_default().insert(group);
            }
        }

        let mut wanted: HashMap<(i64, String), String> = HashMap::new();
        for person in &state.people {
            if Some(person.id) == state.me {
                continue;
            }
            let Some(v) = person.voice.as_ref().filter(|v| v.room == room) else { continue };
            for track in &v.tracks {
                if track.codec.is_video() {
                    continue;
                }
                let accompanied = track
                    .group
                    .as_deref()
                    .is_some_and(|g| watched_groups.get(&person.id).is_some_and(|gs| gs.contains(g)));
                if !track.on_request || accompanied {
                    wanted.insert((person.id, track.name.clone()), track.note.clone());
                }
            }
        }

        self.receiving.retain(|k, active| {
            !active._stream.is_over() && wanted.get(k).is_some_and(|note| *note == active.note)
        });

        for ((user, name), note) in wanted {
            if self.receiving.contains_key(&(user, name.clone())) {
                continue;
            }
            let key = next_key();
            let source = Source::Person(user, key);
            let track = if note.is_empty() { Track::People } else { Track::Streams };
            let (tx, rx) = mpsc::channel();
            lock(&INBOXES).insert(source, (note.clone(), rx));
            let Some(voice) = self.graph.add_voice(source, track) else {
                lock(&INBOXES).remove(&source);
                continue;
            };
            let stream = self.client.stream().receive(user, name.clone(), move |event| {
                if let Received::Packet(p) = event {
                    let _ = tx.send((p.time, p.data));
                }
            });
            self.receiving.insert((user, name), ActiveIncoming { note, _stream: stream, _voice: voice });
        }
    }
}

impl Plugin for Monitor {
    fn view(&mut self) -> Vec<ui::Part> {
        let state = self.client.state();
        self.sync_exits(state.room, state.connected);
        self.sync_incoming(&state);

        let mut parts = vec![];
        if self.graph.graph_open() {
            let active = lock(&LOOPBACK).is_some();
            let title = if active {
                state.t("node.channel.self_test_stop")
            } else {
                state.t("node.channel.self_test_start")
            };
            let mut row = vec![ui::button("check", title).small()];
            if active {
                row.push(ui::text(state.t("node.channel.self_test_hint")).text_size(12.0));
            }
            let backend = self.graph.backend();
            let client_cb = self.client.clone();
            let on_input: Arc<dyn Fn(&str, ui::Input) + Send + Sync> = Arc::new(move |id, input| {
                if id == "check" && input == ui::Input::Click {
                    let mut guard = lock(&LOOPBACK);
                    if guard.take().is_none()
                        && let Some(b) = backend.clone()
                    {
                        let key = next_key();
                        let source = Source::Local(key);
                        let (tx, rx) = mpsc::channel();
                        lock(&INBOXES).insert(source, (String::new(), rx));
                        *guard = Some((tx, VoiceGuard::start(b, source, Track::People)));
                    }
                    client_cb.ui().redraw();
                }
            });
            self.graph.set_ui(
                "channel",
                AudioUi { before_graph: vec![ui::wrap(row).gap(8.0)], on_input: Some(on_input), ..Default::default() },
            );
            self.ui_shown = true;
        } else {
            *lock(&LOOPBACK) = None;
            if self.ui_shown {
                self.graph.clear_ui("channel");
                self.ui_shown = false;
            }
        }

        let mut volumes = lock(&VOLUMES);
        volumes.0.clone_from(&state.server);
        let Some(room) = state.room else { return parts };
        for person in &state.people {
            let Some(v) = person.voice.as_ref().filter(|v| v.room == room && Some(person.id) != state.me) else {
                continue;
            };
            let notes: BTreeSet<&str> =
                v.tracks.iter().filter(|t| !t.codec.is_video()).map(|t| t.note.as_str()).collect();
            if notes.is_empty() {
                continue;
            }
            let rows = notes.into_iter().flat_map(|note| {
                let p = volumes.1.get(&(state.server.clone(), person.id, note.to_owned())).copied().unwrap_or(NORMAL);
                [
                    ui::text(if note.is_empty() { state.t("node.channel.voice") } else { note }).text_size(12.0).cut(),
                    ui::row([
                        ui::slider(format!("vol:{}:{note}", person.id), p as f32, (0.0, MAX_VOLUME as f32), 5.0).grow(),
                        ui::button(format!("rst:{}:{note}", person.id), format!("{p} %"))
                            .small()
                            .look(ui::Look::Plain)
                            .tooltip(state.t("node.channel.reset_volume")),
                    ]),
                ]
            });
            parts.push(ui::Part::after(
                ui::Region::PersonMenu(person.id),
                ui::section(state.t("node.channel.local_volume"), rows),
            ));
        }
        parts
    }

    fn input(&mut self, id: &str, input: ui::Input) {
        let (rest, percent) = match (id.strip_prefix("vol:"), id.strip_prefix("rst:"), input) {
            (Some(r), _, ui::Input::Value(v)) => (r, v.round().clamp(0.0, MAX_VOLUME as f32) as u32),
            (_, Some(r), ui::Input::Click) => (r, NORMAL),
            _ => return,
        };
        let Some((Ok(user), note)) = rest.split_once(':').map(|(u, n)| (u.parse(), n)) else { return };
        let key = (self.client.state().server.clone(), user, note.to_owned());
        let mut volumes = lock(&VOLUMES);
        if percent == NORMAL {
            volumes.1.remove(&key);
        } else {
            volumes.1.insert(key, percent);
        }
        save_volumes(&self.client.data().join("volumes.txt"), &volumes.1);
    }
}

const fn switch(id: &'static str, name: &'static str, initial: f32) -> Param {
    Param { id, name, initial, control: Control::Switch }
}

const VIEWERS: Param = switch("on_request", "node.channel.viewers_only", 0.0);
const PEOPLE: Kind = Kind {
    id: "people",
    name: "node.channel.people_name",
    about: "node.channel.people_about",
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
        name: "node.channel.streams_name",
        about: "node.channel.streams_about",
        outputs: STEREO,
        ..PEOPLE
    },
    Kind {
        id: "out",
        role: Role::Exit(&Exit { on_request: Some(VIEWERS), media: &[("voice", 0.0)] }),
        name: "node.channel.out_name",
        about: "node.channel.out_about",
        inputs: MONO_OR_STEREO,
        outputs: &[],
        params: &[switch("voice", "node.channel.voice", 1.0), VIEWERS],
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
    voice: bool,
    encoder: Result<Encoder, String>,
    frame: Vec<f32>,
    time: u64,
    active: bool,
    activity: Activity,
    was_speaking: bool,
}

fn encoder(voice: bool) -> opus::Result<Encoder> {
    let (application, signal, channels, bitrate) = match voice {
        true => (Application::Voip, Signal::Voice, Channels::Mono, 48_000),
        false => (Application::Audio, Signal::Music, Channels::Stereo, 128_000),
    };
    let mut new = Encoder::new(SAMPLE_RATE, Channels::Stereo, application)?;
    new.set_force_channels(Some(channels))?;
    new.set_bitrate(Bitrate::Bits(bitrate))?;
    new.set_signal(signal)?;
    new.set_inband_fec(true)?;
    new.set_packet_loss_perc(5)?;
    Ok(new)
}

impl Outgoing {
    fn new() -> Self {
        static START: LazyLock<Instant> = LazyLock::new(Instant::now);
        Self {
            voice: false,
            encoder: Err("not configured".into()),
            frame: vec![],
            time: START.elapsed().as_millis() as u64 * u64::from(SAMPLE_RATE / 1000),
            active: false,
            activity: Activity::default(),
            was_speaking: false,
        }
    }
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        if self.was_speaking
            && let Some(c) = lock(&CLIENT).as_ref()
        {
            c.stream().set_speaking(None, false);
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
        let [mono, left, right] = block.inputs else { return Err("no input".into()) };
        let sounds = block.inputs.as_flattened().iter().any(|s| *s != 0.0);
        self.active |= sounds;
        self.frame.extend((0..CHUNK).flat_map(|i| [left[i], right[i]].map(|s| mono[i] + s)));
        let loop_to = lock(&LOOPBACK).as_ref().map(|(tx, _)| tx.clone());
        let is_voice_exit = lock(&EXITS).get(block.slot).is_some_and(|(info, _)| info.note.is_empty());
        let speaking = loop_to.is_none() && is_voice_exit && self.activity.tick(self.frame.len() >= 2 * FRAME && self.active);
        if speaking != self.was_speaking {
            self.was_speaking = speaking;
            if let Some(c) = lock(&CLIENT).as_ref() {
                c.stream().set_speaking(None, speaking);
            }
        }
        if self.frame.len() < 2 * FRAME {
            return Ok(());
        }
        if std::mem::take(&mut self.active) {
            let data = self.encoder.as_mut().map_err(|e| e.clone())?.encode_vec_float(&self.frame, 1275);
            let data: Arc<[u8]> = data.map_err(|e| e.to_string())?.into();
            match loop_to {
                Some(tx) => {
                    if tx.send((self.time, data)).is_err() {
                        *lock(&LOOPBACK) = None;
                    }
                }
                None => {
                    if let Some((_, out)) = lock(&EXITS).get(block.slot) {
                        out.send(self.time, &data);
                    }
                }
            }
        }
        self.frame.clear();
        self.time += FRAME as u64;
        Ok(())
    }
}

/// One incoming audio track of somebody (or local loopback).
struct Incoming {
    source: Source,
    note: String,
    inbox: Option<mpsc::Receiver<RawPacket>>,
    activity: Activity,
    was_speaking: bool,
    jitter: JitterBuffer,
    decoder: Decoder,
    pcm: Vec<f32>,
}

impl Incoming {
    fn new(source: Source) -> Result<Self, String> {
        let decoder = Decoder::new(SAMPLE_RATE, Channels::Stereo).map_err(|e| e.to_string())?;
        let (note, inbox) = lock(&INBOXES).remove(&source).map_or((String::new(), None), |(n, rx)| (n, Some(rx)));
        Ok(Self {
            source,
            note,
            inbox,
            activity: Activity::default(),
            was_speaking: false,
            jitter: JitterBuffer::default(),
            decoder,
            pcm: vec![],
        })
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if self.was_speaking
            && let Source::Person(id, _) = self.source
            && let Some(c) = lock(&CLIENT).as_ref()
        {
            c.stream().set_speaking(Some(id), false);
        }
    }
}

impl Node for Incoming {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        if self.inbox.is_none()
            && let Some((note, rx)) = lock(&INBOXES).remove(&self.source)
        {
            self.note = note;
            self.inbox = Some(rx);
        }
        let mut got = false;
        if let Some(rx) = &self.inbox {
            while let Ok((time, data)) = rx.try_recv() {
                self.jitter.push(time, data);
                got = true;
            }
        }
        if let Source::Person(id, _) = self.source
            && self.note.is_empty()
        {
            let speaking = self.activity.tick(got);
            if speaking != self.was_speaking {
                self.was_speaking = speaking;
                if let Some(c) = lock(&CLIENT).as_ref() {
                    c.stream().set_speaking(Some(id), speaking);
                }
            }
        }
        if self.pcm.is_empty() {
            let mut buf = [0.0f32; MAX_DECODED * 2];
            let decoded = match self.jitter.pop() {
                Playout::Packet(data) => self.decoder.decode_float(&data, &mut buf, false),
                Playout::Lost(Some(next)) => self.decoder.decode_float(&next, &mut buf[..FRAME * 2], true),
                Playout::Lost(None) => self.decoder.decode_float(&[], &mut buf[..FRAME * 2], false),
                Playout::Silence => Ok(FRAME),
            };
            let frames = decoded.unwrap_or_else(|e| {
                debug!("opus decode: {e}");
                FRAME
            });
            self.pcm.extend(&buf[..frames.next_multiple_of(CHUNK) * 2]);
        }
        let scale = match self.source {
            Source::Person(id, _) => gain(id, &self.note),
            _ => 1.0,
        };
        for (i, both) in self.pcm.drain(..2 * CHUNK).as_slice().chunks(2).enumerate() {
            block.outputs.iter_mut().zip(both).for_each(|(side, s)| side[i] = *s * scale);
        }
        Ok(())
    }
}
