//! Soundpad: plays the user's sound files into the voice channel.

mod clip;
mod files;
mod page;

use std::collections::VecDeque;

use sleep_plugin::sound::{Block, CHUNK, Control, Event, Kind, MONO, Node, Param};

use crate::page::Page;

const ID: &str = "soundpad";

const PARAMS: &[Param] = &[Param {
    id: "volume",
    name: "Громкость звуков",
    initial: 50.0,
    control: Control::Range { min: 0.0, max: 100.0, step: 10.0, unit: "%" },
}];

sleep_plugin::export!(|client| {
    client.sound().offer(NODES);
    Ok(Box::new(Page::new(client)))
});

const NODES: &[Kind] = &[Kind {
    id: ID,
    name: "Саундпад",
    about: "Включает звуки в голосовой канал",
    inputs: &[],
    outputs: MONO,
    params: PARAMS,
    create: |_, _| Ok(Box::new(Soundpad::default())),
}];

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
        // Squared: closer to how loudness is perceived.
        self.volume = (values[0] / 100.0).powi(2);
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

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        if self.playing.is_empty() {
            return Ok(());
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

#[cfg(test)]
mod tests {
    use sleep_plugin::sound::Samples;

    use super::*;

    fn run(pad: &mut Soundpad) -> Samples {
        let mut output = [[0.0; CHUNK]];
        pad.process(&mut Block { inputs: &[], outputs: &mut output, speech: 0.0 }).unwrap();
        output[0]
    }

    const SILENCE: Samples = [0.0; CHUNK];

    #[test]
    fn overlapping_clips_add_up_and_end() {
        let mut pad = Soundpad::default();
        pad.configure(&[100.0]);
        pad.event(Event::Message(Box::new(Message::Play(vec![0.1; CHUNK + 10]))));
        pad.event(Event::Message(Box::new(Message::Play(vec![0.2; CHUNK]))));
        assert!((run(&mut pad)[0] - 0.3).abs() < 1e-6);
        let rest = run(&mut pad);
        assert_eq!((rest[9], rest[10]), (0.1, 0.0));
        assert_eq!(run(&mut pad), SILENCE);
    }

    #[test]
    fn a_clip_plays_until_it_is_stopped() {
        let mut pad = Soundpad::default();
        pad.configure(&[50.0]);
        for stop in [Event::Stop, Event::Message(Box::new(Message::Stop))] {
            pad.event(Event::Message(Box::new(Message::Play(vec![0.1; CHUNK * 9]))));
            assert!(run(&mut pad)[0] > 0.0);
            pad.event(stop);
            assert_eq!(run(&mut pad), SILENCE);
        }
    }
}
