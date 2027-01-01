//! Mixes the clips that are played and sends them to the room, as a stream of its own.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use sleep_plugin::Client;
use sleep_plugin::sound::{CHUNK, SAMPLE_RATE};
use sleep_plugin::stream::{Content, Outgoing};

const MAX_PLAYING: usize = 8;
/// After a clip, so that nobody has to guess how it ends: 200 ms.
const TAIL: usize = SAMPLE_RATE as usize / 5;

pub enum Message {
    Play(Vec<f32>),
    Stop,
    /// A factor.
    Volume(f32),
}

/// Ends when it is dropped.
pub struct Player {
    pub room: i64,
    stream: Outgoing,
    messages: Sender<Message>,
}

impl Player {
    pub fn start(client: &Client, room: i64) -> Self {
        let stream = client.stream().start(room, Content::Aloud, "Саундпад");
        let (messages, inbox) = mpsc::channel();
        let out = stream.clone();
        std::thread::spawn(move || run(&out, &inbox));
        Self { room, stream, messages }
    }

    pub fn is_over(&self) -> bool {
        self.stream.is_over()
    }

    pub fn send(&self, message: Message) {
        let _ = self.messages.send(message);
    }
}

fn run(out: &Outgoing, inbox: &Receiver<Message>) {
    // With the position reached in each; they may overlap.
    let mut playing: Vec<(Vec<f32>, usize)> = vec![];
    let (mut volume, mut due) = (1.0, Instant::now());
    loop {
        let wait = if playing.is_empty() { Duration::MAX } else { due.saturating_duration_since(Instant::now()) };
        match inbox.recv_timeout(wait) {
            Ok(Message::Play(mut clip)) => {
                if playing.is_empty() {
                    due = Instant::now();
                } else if playing.len() == MAX_PLAYING {
                    playing.remove(0);
                }
                clip.resize(clip.len() + TAIL, 0.0);
                playing.push((clip, 0));
            }
            Ok(Message::Stop) => playing.iter_mut().for_each(|p| *p = (vec![0.0; TAIL], 0)),
            Ok(Message::Volume(new)) => volume = new,
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {
                let mut block = [0.0; 2 * CHUNK];
                for (clip, position) in &mut playing {
                    for (both, s) in block.as_chunks_mut::<2>().0.iter_mut().zip(&clip[*position..]) {
                        both.iter_mut().for_each(|o| *o += s * volume);
                    }
                    *position += CHUNK;
                }
                playing.retain(|(clip, position)| *position < clip.len());
                out.sound(&block);
                due += Duration::from_millis(10);
            }
        }
    }
}
