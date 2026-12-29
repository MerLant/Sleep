//! Soundpad: plays the user's sound files into the voice channel.

mod clip;
mod files;
mod page;

use std::collections::VecDeque;

use sleep_plugin::{Block, CHUNK, Control, Event, Node, Param, Place, Plugin, Track};

const ID: &str = "soundpad";

const PARAMS: &[Param] = &[
    Param {
        id: "volume",
        name: "Громкость звуков",
        initial: 50.0,
        control: Control::Range { min: 0.0, max: 100.0, step: 10.0, unit: "%" },
    },
    Param { id: "monitor", name: "Слышать самому", initial: 1.0, control: Control::Switch },
];

sleep_plugin::export! {
    nodes: &[Plugin {
        id: ID,
        name: "Саундпад",
        about: "Включает звуки в голосовой канал",
        place: Place::Beside,
        max_channels: 2,
        on_by_default: Some(Track::Microphone),
        params: PARAMS,
        create: |_| Ok(Box::new(Soundpad::default())),
    }],
    ui: Some(page::open),
}

/// From the page to the node.
enum Message {
    Play(Vec<f32>),
    Stop,
}

#[derive(Default)]
struct Soundpad {
    /// Clips with the position reached in each; they may overlap.
    playing: VecDeque<(Vec<f32>, usize)>,
    volume: f32,
    monitored: bool,
}

impl Soundpad {
    const MAX_PLAYING: usize = 8;

    fn play(&mut self, clip: Vec<f32>) {
        if self.playing.len() == Self::MAX_PLAYING {
            self.playing.pop_front();
        }
        self.playing.push_back((clip, 0));
    }
}

impl Node for Soundpad {
    fn configure(&mut self, values: &[f32]) {
        if let [volume, monitored] = values {
            // Squared: closer to how loudness is perceived.
            self.volume = (volume / 100.0).powi(2);
            self.monitored = *monitored != 0.0;
        }
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Message(message) => match message.downcast().map(|m| *m) {
                Ok(Message::Play(clip)) => self.play(clip),
                Ok(Message::Stop) => self.playing.clear(),
                Err(_) => {}
            },
            Event::Stop => self.playing.clear(),
        }
    }

    fn process(&mut self, block: &mut Block) -> Result<(), String> {
        if self.playing.is_empty() {
            return Ok(());
        }
        let mut own = [0.0; CHUNK];
        for (clip, position) in &mut self.playing {
            let rest = &clip[*position..];
            own.iter_mut().zip(rest).for_each(|(o, s)| *o += s * self.volume);
            *position += rest.len().min(CHUNK);
        }
        self.playing.retain(|(clip, position)| *position < clip.len());
        // Clips are mono: the same in every channel.
        let add = |to: &mut [[f32; CHUNK]]| {
            to.iter_mut().for_each(|side| side.iter_mut().zip(&own).for_each(|(s, o)| *s += o));
        };
        add(&mut block.sounds);
        block.flags |= Block::SOUNDS;
        if self.monitored {
            add(&mut block.monitor);
            block.flags |= Block::MONITOR;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One block with the gate closed and a loud microphone.
    fn run(pad: &mut Soundpad) -> Block {
        let mut block = Block::mono([0.7; CHUNK], 0.0);
        block.samples[1] = [0.7; CHUNK];
        block.channels = 2;
        block.flags = 0;
        pad.process(&mut block).unwrap();
        block
    }

    #[test]
    fn overlapping_clips_add_up_and_end() {
        let mut pad = Soundpad::default();
        pad.configure(&[100.0, 1.0]);
        pad.event(Event::Message(Box::new(Message::Play(vec![0.1; CHUNK + 10]))));
        pad.event(Event::Message(Box::new(Message::Play(vec![0.2; CHUNK]))));
        let first = run(&mut pad);
        // The voice stays as it is, and the gate stays closed for it.
        assert!(first.samples == [[0.7; CHUNK]; 2] && !first.has(Block::ACTIVE));
        assert!((first.sounds[1][0] - 0.3).abs() < 1e-6 && first.has(Block::SOUNDS));
        assert_eq!(first.monitor, first.sounds);
        assert_eq!(first.sounds[0], first.sounds[1]);
        let second = run(&mut pad);
        assert_eq!((second.sounds[0][9], second.sounds[0][10]), (0.1, 0.0));
        assert_eq!(run(&mut pad).flags, 0);
    }

    #[test]
    fn a_clip_plays_until_it_is_stopped() {
        let mut pad = Soundpad::default();
        pad.configure(&[50.0, 0.0]);
        for stop in [Event::Stop, Event::Message(Box::new(Message::Stop))] {
            pad.event(Event::Message(Box::new(Message::Play(vec![0.1; CHUNK * 9]))));
            let block = run(&mut pad);
            assert!(block.has(Block::SOUNDS) && !block.has(Block::MONITOR));
            pad.event(stop);
            assert_eq!(run(&mut pad).flags, 0);
        }
    }
}
