//! Soundpad: plays the user's sound files into the voice channel. The client
//! keeps the files and shows a button for each.

mod clip;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc;

use sleep_plugin::{Block, CHUNK, Control, Event, Files, Node, Param, Place, Plugin, Track, soft_clip};

sleep_plugin::export! {
    nodes: &[Plugin {
        id: "soundpad",
        name: "Саундпад",
        about: "Включает звуки в голосовой канал",
        place: Place::AfterGate,
        max_channels: 2,
        on_by_default: Some(Track::Microphone),
        params: &[
            Param {
                id: "volume",
                name: "Громкость звуков",
                initial: 50.0,
                control: Control::Range { min: 0.0, max: 100.0, step: 10.0, unit: "%" },
            },
            Param { id: "monitor", name: "Слышать самому", initial: 1.0, control: Control::Switch },
        ],
        files: Some(Files { types: clip::TYPES, check: |path| clip::load(path).map(drop) }),
        create: |_| Ok(Box::new(Soundpad::new())),
    }],
}

struct Soundpad {
    /// Clips on their way from the threads that read them.
    loaded: mpsc::Receiver<Vec<f32>>,
    loader: mpsc::Sender<Vec<f32>>,
    /// Clips with the position reached in each; they may overlap.
    playing: VecDeque<(Vec<f32>, usize)>,
    volume: f32,
    monitored: bool,
}

impl Soundpad {
    const MAX_PLAYING: usize = 8;

    fn new() -> Self {
        let (loader, loaded) = mpsc::channel();
        Self { loaded, loader, playing: VecDeque::new(), volume: 0.0, monitored: false }
    }

    /// Reads the file on a thread of its own: this is the audio thread.
    fn open(&self, path: PathBuf) {
        let loader = self.loader.clone();
        let _ = std::thread::Builder::new().name("soundpad".into()).spawn(move || match clip::load(&path) {
            Ok(clip) => drop(loader.send(clip)),
            Err(e) => eprintln!("soundpad: {}: {e}", path.display()),
        });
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
            Event::File(path) => self.open(path),
            Event::Stop => {
                self.playing.clear();
                // Forgets the clips that are still being read, too.
                (self.loader, self.loaded) = mpsc::channel();
            }
        }
    }

    fn process(&mut self, block: &mut Block) -> Result<(), String> {
        for clip in self.loaded.try_iter() {
            if self.playing.len() == Self::MAX_PLAYING {
                self.playing.pop_front();
            }
            self.playing.push_back((clip, 0));
        }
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
        let was_active = block.has(Block::ACTIVE);
        // Clips are mono: the same in every channel.
        for (samples, monitor) in block.channels() {
            if !was_active {
                samples.fill(0.0);
            }
            samples.iter_mut().zip(&own).for_each(|(s, o)| *s = soft_clip(*s + o));
            if self.monitored {
                monitor.iter_mut().zip(&own).for_each(|(m, o)| *m += o);
            }
        }
        block.flags |= Block::ACTIVE | Block::MUSIC;
        if self.monitored {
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
        let mut pad = Soundpad::new();
        pad.configure(&[100.0, 1.0]);
        pad.loader.send(vec![0.1; CHUNK + 10]).unwrap();
        pad.loader.send(vec![0.2; CHUNK]).unwrap();
        let first = run(&mut pad);
        // The microphone must not leak out with the clip.
        assert!((first.samples[1][0] - 0.3).abs() < 1e-6 && first.has(Block::ACTIVE));
        assert_eq!(first.monitor, first.samples);
        assert_eq!(first.samples[0], first.samples[1]);
        let second = run(&mut pad);
        assert_eq!((second.samples[0][9], second.samples[0][10]), (0.1, 0.0));
        assert_eq!(run(&mut pad).flags, 0);
    }

    #[test]
    fn a_file_plays_until_it_is_stopped() {
        let path = std::env::temp_dir().join(format!("sleep-soundpad-{}.wav", std::process::id()));
        std::fs::write(&path, clip::tests::wav(44_100, 2, 1.0)).unwrap();
        let mut pad = Soundpad::new();
        pad.configure(&[50.0, 0.0]);
        pad.event(Event::File(path.clone()));
        let started = (0..500).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            run(&mut pad).has(Block::ACTIVE)
        });
        assert!(started && !run(&mut pad).has(Block::MONITOR));
        pad.event(Event::Stop);
        assert_eq!(run(&mut pad).flags, 0);

        // Stopped while it was being read: never heard.
        pad.event(Event::File(path.clone()));
        pad.event(Event::Stop);
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert_eq!(run(&mut pad).flags, 0);
        std::fs::remove_file(path).unwrap();
    }
}
