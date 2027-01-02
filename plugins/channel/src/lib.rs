//! The ends of the room, as nodes: an exit makes Opus packets of the sound that gets to it, and
//! those of the others become sound again, each through a jitter buffer.

mod jitter;

use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use jitter::{JitterBuffer, Playout};
use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use sleep_plugin::sound::{
    Block, CHUNK, Codec, Control, Exit, Kind, MONO, MONO_OR_STEREO, Node, Packet, Param, Player, Role, Route,
    SAMPLE_RATE, STEREO, Track,
};
use sleep_plugin::{Client, Plugin, ui};
use tracing::debug;

/// 20 ms: one Opus packet.
const FRAME: usize = 2 * CHUNK;
/// Longest Opus packet: 120 ms.
const MAX_DECODED: usize = 5760;

/// When set, `Outgoing` loops encoded packets into this local player instead of the room.
static LOOPBACK: Mutex<Option<Player>> = Mutex::new(None);

fn loopback() -> MutexGuard<'static, Option<Player>> {
    LOOPBACK.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn open(client: Client) -> Result<Box<dyn Plugin>, String> {
    client.sound().offer(NODES);
    Ok(Box::new(Monitor { client, active: None }))
}

sleep_plugin::export!(open);

struct Monitor {
    client: Client,
    active: Option<Player>,
}

impl Monitor {
    fn stop(&mut self) {
        if self.active.take().is_some() {
            *loopback() = None;
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Plugin for Monitor {
    fn view(&mut self) -> Vec<ui::Part> {
        if !self.client.state().graph {
            self.stop();
            return vec![];
        }
        let title = if self.active.is_some() { "Закончить проверку" } else { "Проверить на себе" };
        let mut row = vec![ui::button("check", title).small()];
        if self.active.is_some() {
            row.push(
                ui::text("Вас не слышно в канале. Наденьте наушники, чтобы избежать обратной связи.").text_size(12.0),
            );
        }
        vec![ui::Part::before(ui::Region::Graph, ui::wrap(row).gap(8.0))]
    }

    fn input(&mut self, id: &str, input: ui::Input) {
        if id != "check" || input != ui::Input::Click {
            return;
        }
        if self.active.is_some() {
            self.stop();
        } else {
            let player = self.client.sound().player("");
            *loopback() = Some(player.clone());
            self.active = Some(player);
        }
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
    create: |_, _| Ok(Box::new(Incoming::new()?)),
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
        role: Role::Exit(&Exit { codec: Codec::Opus, on_request: Some(VIEWERS), media: &[("voice", 0.0)] }),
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
        let loop_to = loopback().clone();
        block.speaking = loop_to.is_none() && self.activity.tick(self.frame.len() >= 2 * FRAME && self.active);
        if self.frame.len() < 2 * FRAME {
            return Ok(());
        }
        if std::mem::take(&mut self.active) {
            let data = self.encoder.as_mut().map_err(|e| e.clone())?.encode_vec_float(&self.frame, 1275);
            let packet = Packet { time: self.time, data: data.map_err(|e| e.to_string())?.into() };
            match loop_to {
                Some(player) => player.play(packet),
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
    activity: Activity,
    jitter: JitterBuffer,
    decoder: Decoder,
    /// Decoded, but not played yet: left and right in turn.
    pcm: Vec<f32>,
}

impl Incoming {
    fn new() -> Result<Self, String> {
        let decoder = Decoder::new(SAMPLE_RATE, Channels::Stereo).map_err(|e| e.to_string())?;
        Ok(Self { activity: Activity::default(), jitter: JitterBuffer::default(), decoder, pcm: vec![] })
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
        for (i, both) in self.pcm.drain(..2 * CHUNK).as_slice().chunks(2).enumerate() {
            block.outputs.iter_mut().zip(both).for_each(|(side, s)| side[i] = *s);
        }
        Ok(())
    }
}
