//! The microphone and the speakers, as nodes. Each of them has a device of its own, so there
//! may be several: voices in the headphones, say, and streams in the speakers.

pub mod channels;
pub mod device;
#[cfg(feature = "aec")]
mod echo;
pub mod flow;

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use device::{Line, Open};
use flow::Error;
use rtrb::{Consumer, Producer};
use sleep_plugin::sound::{Block, CHUNK, Control, Kind, MONO, Node, Param};
use sleep_plugin::ui::Part;
use sleep_plugin::{Client, Plugin};
use sleep_plugin_kit::soft_clip;

sleep_plugin::export!(|client| {
    client.sound().offer(NODES);
    *lock(&CLIENT) = Some(client);
    Ok(Box::new(Lists))
});

static CLIENT: Mutex<Option<Client>> = Mutex::new(None);

/// Microphones, and speakers. Asking the system takes too long for whoever draws them.
static NAMES: Mutex<[Vec<String>; 2]> = Mutex::new([vec![], vec![]]);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps [`NAMES`] up to date. Draws nothing.
struct Lists;

impl Plugin for Lists {
    fn view(&mut self) -> Vec<Part> {
        let names = device::names();
        *lock(&NAMES) = names;
        vec![]
    }
}

const fn device(names: fn() -> Vec<String>) -> Param {
    let control = Control::Choice { none: "Как в системе", names };
    Param { id: "device", name: "Устройство", initial: 0.0, control }
}

const VOLUME: Param = Param {
    id: "volume",
    name: "Громкость",
    initial: 100.0,
    control: Control::Range { min: 0.0, max: 200.0, step: 10.0, unit: "%" },
};

pub const NODES: &[Kind] = &[
    Kind {
        id: "in",
        name: "Микрофон",
        about: "Ваш голос",
        inputs: &[],
        outputs: MONO,
        params: &[device(|| lock(&NAMES)[0].clone()), VOLUME],
        create: |_, _| Ok(Box::new(Sound::new("Микрофон", device::input))),
    },
    Kind {
        id: "speakers",
        name: "Динамики",
        about: "То, что слышите вы. У каждых своё устройство: например, голоса в наушники, а стримы в колонки",
        inputs: &["моно", "Л", "П"],
        outputs: &[],
        params: &[device(|| lock(&NAMES)[1].clone()), VOLUME],
        create: |_, _| Ok(Box::new(Sound::new("Динамики", device::output))),
    },
];

/// Changes the volume within this block, as a jump would click.
pub fn fade(samples: &mut [f32], from: f32, to: f32) {
    let step = (to - from) / samples.len() as f32;
    samples.iter_mut().enumerate().for_each(|(i, s)| *s *= from + step * (i + 1) as f32);
}

/// A node with a device.
struct Sound<R> {
    name: &'static str,
    open: Open<R>,
    line: Option<Line<R>>,
    choice: f32,
    /// What the user wants, and what it is now.
    volume: f32,
    now: f32,
    /// Waits until there is enough to go on without a gap.
    dry: bool,
    #[cfg(feature = "aec")]
    echo: echo::Canceller,
}

impl<R: Send + 'static> Sound<R> {
    fn new(name: &'static str, open: Open<R>) -> Self {
        Self {
            name,
            open,
            line: None,
            choice: 0.0,
            volume: 1.0,
            now: 0.0,
            dry: true,
            #[cfg(feature = "aec")]
            echo: Default::default(),
        }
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
    let text = error.map(|e| format!("{name}: {e}")).unwrap_or_default();
    let last = lock(&LAST).insert(name, text.clone()).unwrap_or_default();
    if let Some(client) = lock(&CLIENT).as_ref().filter(|_| last != text && !text.is_empty()) {
        client.ui().notify(text);
    }
}

impl Node for Sound<Consumer<f32>> {
    fn configure(&mut self, values: &[f32]) {
        self.set(values);
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let Some(link) = self.line.as_mut().and_then(Line::get) else { return Ok(()) };
        let waiting = link.ring.slots();
        let need = link.flow.next(waiting).map_err(|e| e.to_string())?;
        self.dry = waiting < if self.dry { link.flow.target } else { need };
        if self.dry {
            return Ok(());
        }
        // The client was stalled: what is old would only be a delay.
        let old = if waiting > 4 * link.flow.target { waiting - link.flow.target } else { 0 };
        let input: Vec<_> = std::iter::from_fn(|| link.ring.pop().ok()).take(old + need).skip(old).collect();
        let out = &mut block.outputs[0];
        out.copy_from_slice(&link.flow.process(&input).map_err(|e| e.to_string())?);
        #[cfg(feature = "aec")]
        self.echo.clean(out);
        fade(out, std::mem::replace(&mut self.now, self.volume), self.volume);
        Ok(())
    }
}

impl Node for Sound<Producer<f32>> {
    fn configure(&mut self, values: &[f32]) {
        self.set(values);
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let [mono, left, right] = block.inputs else { return Err("нет входа".into()) };
        let mut sound: Vec<_> = (0..CHUNK).flat_map(|i| [left[i], right[i]].map(|s| mono[i] + s)).collect();
        let volume = self.volume * block.volume;
        fade(&mut sound, std::mem::replace(&mut self.now, volume), volume);
        #[cfg(feature = "aec")]
        echo::played(&std::array::from_fn(|i| f32::midpoint(sound[2 * i], sound[2 * i + 1])));
        let Some(link) = self.line.as_mut().and_then(Line::get) else { return Ok(()) };
        if link.ring.slots() == link.ring.buffer().capacity() {
            (0..link.flow.target).for_each(|_| _ = link.ring.push(0.0));
        }
        let waiting = link.ring.buffer().capacity() - link.ring.slots();
        // The device is stalled: more would only be a delay.
        if waiting > 4 * link.flow.target {
            return Ok(());
        }
        link.flow.next(waiting).map_err(|e| e.to_string())?;
        let ready = link.flow.process(&sound).map_err(|e| e.to_string())?;
        ready.into_iter().for_each(|s| _ = link.ring.push(soft_clip(s)));
        Ok(())
    }
}
