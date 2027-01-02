//! Soundpad: plays the user's sound files into the voice channel.

mod clip;
mod files;
mod page;

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};

use sleep_audio_common::{Block, CHUNK, Control, Kind, MONO, Node, Param, Role, Route};

use crate::page::Page;

const ID: &str = "soundpad";

const PARAMS: &[Param] = &[Param {
    id: "volume",
    name: "node.soundpad.volume",
    initial: 50.0,
    control: Control::Range { min: 0.0, max: 100.0, step: 10.0, unit: "%" },
}];

sleep_plugin::export!(|client| {
    let offered = sleep_audio_common::offer(&client, NODES);
    Ok(Box::new(Page::new(client, offered)))
});

const NODES: &[Kind] = &[Kind {
    id: ID,
    name: "node.soundpad.name",
    about: "node.soundpad.about",
    inputs: &[],
    outputs: MONO,
    params: PARAMS,
    role: Role::Source(&[Route::Separate(0, false), Route::Play(0)]),
    create: |_, _| Ok(Box::new(Soundpad::new())),
}];

/// From the page to the node.
#[derive(Clone)]
enum Message {
    Play(Arc<[f32]>),
    Stop,
}

static NODES_THERE: Mutex<Vec<Sender<Message>>> = Mutex::new(vec![]);

/// To every node that is there.
fn tell(message: &Message) {
    let mut nodes = NODES_THERE.lock().unwrap_or_else(PoisonError::into_inner);
    nodes.retain(|node| node.send(message.clone()).is_ok());
}

struct Soundpad {
    inbox: Receiver<Message>,
    /// Clips with the position reached in each; they may overlap.
    playing: VecDeque<(Arc<[f32]>, usize)>,
    volume: f32,
}

impl Soundpad {
    const MAX_PLAYING: usize = 8;

    fn new() -> Self {
        let (tx, inbox) = channel();
        NODES_THERE.lock().unwrap_or_else(PoisonError::into_inner).push(tx);
        Self { inbox, playing: VecDeque::new(), volume: 0.0 }
    }

    fn play(&mut self, clip: Arc<[f32]>) {
        if self.playing.len() == Self::MAX_PLAYING {
            self.playing.pop_front();
        }
        self.playing.push_back((clip, 0));
    }
}

impl Node for Soundpad {
    fn configure(&mut self, values: &[f32]) {
        // Squared: closer to how loudness is perceived.
        self.volume = (values[0] / 100.0).powi(2);
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        while let Ok(message) = self.inbox.try_recv() {
            match message {
                Message::Play(clip) => self.play(clip),
                Message::Stop => self.playing.clear(),
            }
        }
        let own = &mut block.outputs[0];
        for (clip, position) in &mut self.playing {
            let rest = &clip[*position..];
            own.iter_mut().zip(rest).for_each(|(o, s)| *o += s * self.volume);
            *position += rest.len().min(CHUNK);
        }
        self.playing.retain(|(clip, position)| *position < clip.len());
        Ok(())
    }
}
