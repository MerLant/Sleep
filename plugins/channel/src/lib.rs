//! The ends of the room, as nodes: an exit makes Opus packets of the sound that gets to it, and
//! those of the others become sound again, each through a jitter buffer.

mod jitter;

use std::sync::LazyLock;
use std::time::Instant;

use jitter::{JitterBuffer, Playout};
use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};
use sleep_plugin::export::Exports;
use sleep_plugin::sound::{
    Block, CHUNK, Control, Kind, MONO, MONO_OR_STEREO, Node, Packet, Param, SAMPLE_RATE, STEREO,
};
use tracing::debug;

/// 20 ms: one Opus packet.
const FRAME: usize = 2 * CHUNK;
/// Longest Opus packet: 120 ms.
const MAX_DECODED: usize = 5760;
/// Probability from which on it is speech.
const SPEECH: f32 = 0.6;
/// An exit closes so many blocks late: 300 ms.
const HOLD: u32 = 30;

/// Linked into the client, so it has no symbol to be found by.
pub const PLUGIN: Exports = Exports::new(|client| {
    client.sound().offer(NODES);
    Ok(Box::new(()))
});

const fn switch(id: &'static str, name: &'static str, initial: f32) -> Param {
    Param { id, name, initial, control: Control::Switch }
}

const PEOPLE: Kind = Kind {
    id: "people",
    name: "Собеседники",
    about: "Каждый отдельно",
    inputs: &[],
    outputs: MONO,
    params: &[],
    recorded: false,
    create: |_, _| Ok(Box::new(Incoming::new()?)),
};

pub const NODES: &[Kind] = &[
    PEOPLE,
    Kind {
        id: "streams",
        name: "Стримы",
        about: "Всё, что не голос: звук экрана, саундпад. Каждый отдельно",
        outputs: STEREO,
        ..PEOPLE
    },
    Kind {
        id: "out",
        name: "Выход",
        about: "Отдельный звук в канал: у остальных для него своя громкость",
        inputs: MONO_OR_STEREO,
        outputs: &[],
        params: &[switch("only_speech", "Только речь", 1.0), switch("on_request", "Только зрителям", 0.0)],
        create: |_, _| Ok(Box::new(Outgoing::new())),
        ..PEOPLE
    },
];

/// Collects blocks until they fill a packet.
struct Outgoing {
    /// In mono while the user speaks. Otherwise in stereo, and while there is a sound.
    only_speech: bool,
    encoder: Result<Encoder, String>,
    /// Left and right in turn.
    frame: Vec<f32>,
    time: u64,
    /// For so many blocks it still sends, so that word endings are not clipped.
    open: u32,
    /// One of the collected blocks is to be sent.
    active: bool,
}

/// Transparent for speech in mono, or else for nearly everything in stereo.
fn encoder(only_speech: bool) -> opus::Result<Encoder> {
    let (application, signal, channels, bitrate) = match only_speech {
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
            only_speech: false,
            encoder: Err("не настроен".into()),
            frame: vec![],
            time: START.elapsed().as_millis() as u64 * u64::from(SAMPLE_RATE / 1000),
            open: 0,
            active: false,
        }
    }
}

impl Node for Outgoing {
    fn configure(&mut self, values: &[f32]) {
        let only_speech = values[0] != 0.0;
        if self.encoder.is_err() || self.only_speech != only_speech {
            self.only_speech = only_speech;
            self.encoder = encoder(only_speech).map_err(|e| e.to_string());
        }
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let [mono, left, right] = block.inputs else { return Err("нет входа".into()) };
        let sounds = block.inputs.as_flattened().iter().any(|s| *s != 0.0);
        let wanted = sounds && (block.speech >= SPEECH || !self.only_speech);
        self.open = if wanted { HOLD } else { self.open.saturating_sub(1) };
        self.active |= self.open > 0;
        self.frame.extend((0..CHUNK).flat_map(|i| [left[i], right[i]].map(|s| mono[i] + s)));
        if self.frame.len() < 2 * FRAME {
            return Ok(());
        }
        if std::mem::take(&mut self.active) {
            let data = self.encoder.as_mut().map_err(|e| e.clone())?.encode_vec_float(&self.frame, 1275);
            block.packets.push(Packet { time: self.time, data: data.map_err(|e| e.to_string())?.into() });
        }
        self.frame.clear();
        // The clock runs through silence, so receivers see pauses as pauses.
        self.time += FRAME as u64;
        Ok(())
    }
}

/// One track of somebody.
struct Incoming {
    jitter: JitterBuffer,
    decoder: Decoder,
    /// Decoded, but not played yet: left and right in turn.
    pcm: Vec<f32>,
}

impl Incoming {
    fn new() -> Result<Self, String> {
        let decoder = Decoder::new(SAMPLE_RATE, Channels::Stereo).map_err(|e| e.to_string())?;
        Ok(Self { jitter: JitterBuffer::default(), decoder, pcm: vec![] })
    }
}

impl Node for Incoming {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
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
