//! The microphone and the speakers, as nodes. Each of them has a device of its own, so there
//! may be several: voices in the headphones, say, and streams in the speakers.

pub mod channels;
pub mod device;
pub mod flow;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::flow::{Error, Inlet, fade};
use device::{Line, Open, Outlet};
use sleep_audio_common::{Block, CHUNK, Control, Kind, MONO, MONO_OR_STEREO, Node, Param, Role, Route, Track};
use sleep_plugin::ext::Provided;
use sleep_plugin::ui::Part;
use sleep_plugin::{Client, Plugin};

sleep_plugin::export!(|client| {
    let offered = sleep_audio_common::offer(&client, NODES);
    *lock(&CLIENT) = Some(client.clone());
    Ok(Box::new(Lists { client, _offered: offered }))
});

static CLIENT: Mutex<Option<Client>> = Mutex::new(None);
static MUTED: AtomicBool = AtomicBool::new(false);
static DEAFENED: AtomicBool = AtomicBool::new(false);

/// Microphones, and speakers. Asking the system takes too long for whoever draws them.
static NAMES: Mutex<[Vec<String>; 2]> = Mutex::new([vec![], vec![]]);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps [`NAMES`], [`MUTED`] and [`DEAFENED`] up to date. Draws nothing.
struct Lists {
    client: Client,
    _offered: Provided,
}

impl Plugin for Lists {
    fn view(&mut self) -> Vec<Part> {
        let state = self.client.state();
        MUTED.store(state.muted || state.deafened, Ordering::Relaxed);
        DEAFENED.store(state.deafened, Ordering::Relaxed);
        let names = device::names();
        *lock(&NAMES) = names;
        vec![]
    }
}

const fn device(names: fn() -> Vec<String>) -> Param {
    let control = Control::Choice { none: "node.devices.system_default", names };
    Param { id: "device", name: "node.devices.device", initial: 0.0, control }
}

const VOLUME: Param = Param {
    id: "volume",
    name: "node.devices.volume",
    initial: 100.0,
    control: Control::Range { min: 0.0, max: 200.0, step: 10.0, unit: "%" },
};

const MIC_NAME: &str = "node.devices.mic_name";
const SPEAKERS_NAME: &str = "node.devices.speakers_name";

pub const NODES: &[Kind] = &[
    Kind {
        id: "in",
        name: MIC_NAME,
        about: "node.devices.mic_about",
        inputs: &[],
        outputs: MONO,
        params: &[device(|| lock(&NAMES)[0].clone()), VOLUME],
        role: Role::Input(Track::Microphone, Route::Send(0)),
        create: |_, _| Ok(Box::new(Sound::new(MIC_NAME, device::input))),
    },
    Kind {
        id: "speakers",
        name: SPEAKERS_NAME,
        about: "node.devices.speakers_about",
        inputs: MONO_OR_STEREO,
        outputs: &[],
        params: &[device(|| lock(&NAMES)[1].clone()), VOLUME],
        role: Role::Playback,
        create: |_, _| Ok(Box::new(Sound::new(SPEAKERS_NAME, device::output))),
    },
];

/// A node with a device.
struct Sound<R> {
    name: &'static str,
    open: Open<R>,
    line: Option<Line<R>>,
    choice: f32,
    /// What the user wants, and what it is now.
    volume: f32,
    now: f32,
}

impl<R: Send + 'static> Sound<R> {
    fn new(name: &'static str, open: Open<R>) -> Self {
        Self { name, open, line: None, choice: 0.0, volume: 1.0, now: 0.0 }
    }

    fn set(&mut self, values: &[f32]) {
        // Squared: closer to how loudness is perceived.
        self.volume = (values[1] / 100.0).powi(2);
        if self.line.is_none() || self.choice != values[0] {
            let name = self.name;
            self.choice = values[0];
            self.line = Some(Line::new(self.choice, self.open, move |e| told(name, e)));
        }
    }
}

/// Tells the user of an error once, though many nodes may have it, again and again.
fn told(name: &'static str, error: Option<Error>) {
    static LAST: Mutex<BTreeMap<&str, String>> = Mutex::new(BTreeMap::new());
    let client = lock(&CLIENT).clone();
    let label = client.as_ref().map(|c| c.state().t(name).to_owned()).unwrap_or_else(|| name.to_owned());
    let text = error.map(|e| format!("{label}: {e}")).unwrap_or_default();
    let last = lock(&LAST).insert(name, text.clone()).unwrap_or_default();
    if let Some(client) = client.filter(|_| last != text && !text.is_empty()) {
        client.ui().notify(text);
    }
}

impl Node for Sound<Inlet> {
    fn configure(&mut self, values: &[f32]) {
        self.set(values);
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let Some(link) = self.line.as_mut().and_then(Line::get) else { return Ok(()) };
        let Some(sound) = link.take().map_err(|e| e.to_string())? else { return Ok(()) };
        if MUTED.load(Ordering::Relaxed) {
            return Ok(());
        }
        let out = &mut block.outputs[0];
        out.copy_from_slice(&sound);
        fade(out, std::mem::replace(&mut self.now, self.volume), self.volume);
        Ok(())
    }
}

impl Node for Sound<Outlet> {
    fn configure(&mut self, values: &[f32]) {
        self.set(values);
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let [mono, left, right] = block.inputs else {
            return Err(lock(&CLIENT)
                .as_ref()
                .map(|c| c.state().t("node.devices.no_input").to_owned())
                .unwrap_or_else(|| "no input".into()));
        };
        let mut sound: Vec<_> = if DEAFENED.load(Ordering::Relaxed) {
            vec![0.0; CHUNK * 2]
        } else {
            (0..CHUNK).flat_map(|i| [left[i], right[i]].map(|s| mono[i] + s)).collect()
        };
        fade(&mut sound, std::mem::replace(&mut self.now, self.volume), self.volume);
        let Some(link) = self.line.as_mut().and_then(Line::get) else { return Ok(()) };
        if link.ring.slots() == link.ring.buffer().capacity() {
            (0..link.flow.target).for_each(|_| _ = link.ring.push(0.0));
        }
        let waiting = link.ring.buffer().capacity() - link.ring.slots();
        // The device is stalled: more would only be a delay.
        if waiting > 4 * link.flow.target {
            return Ok(());
        }
        for (dst, pair) in block.played.iter_mut().zip(sound.chunks_exact(2)) {
            *dst = f32::midpoint(pair[0], pair[1]);
        }
        link.flow.next(waiting).map_err(|e| e.to_string())?;
        let ready = link.flow.process(&sound).map_err(|e| e.to_string())?;
        ready.into_iter().for_each(|s| _ = link.ring.push(soft_clip(s)));
        Ok(())
    }
}

/// Transparent below 0.8, then bends smoothly towards 1.0, so several loud
/// sounds do not produce hard clipping.
pub fn soft_clip(x: f32) -> f32 {
    const KNEE: f32 = 0.8;
    let a = x.abs();
    if a <= KNEE {
        return x;
    }
    x.signum() * (KNEE + (1.0 - KNEE) * ((a - KNEE) / (1.0 - KNEE)).tanh())
}
