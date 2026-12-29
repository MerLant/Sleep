//! The user's chain of nodes for one track: the microphone or a received voice.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::mpsc::{self, TryRecvError};

use sleep_plugin::{Block, Event, Node};

use crate::CHUNK;
use crate::extension::{Active, Extension};
use crate::nodes::RnNoise;

type Created = Result<Box<dyn Node>, String>;

enum State {
    /// Plugins may be slow to create, so they do it on a thread of their own.
    Loading(mpsc::Receiver<Created>),
    Ready(Box<dyn Node>),
    /// The signal passes by.
    Failed,
}

struct Slot {
    extension: &'static Extension,
    values: Vec<f32>,
    state: State,
}

impl Slot {
    fn new(extension: &'static Extension, values: Vec<f32>) -> Self {
        let create = {
            let values = values.clone();
            move || {
                extension.create().map(|mut node| {
                    node.configure(&values);
                    node
                })
            }
        };
        let state = if extension.is_built_in() {
            create().map_or(State::Failed, State::Ready)
        } else {
            let (tx, rx) = mpsc::channel();
            // If the thread does not start, `tx` is dropped and `process` reports it.
            let _ = std::thread::Builder::new().name("audio-plugin".into()).spawn(move || tx.send(create()));
            State::Loading(rx)
        };
        Self { extension, values, state }
    }

    fn configure(&mut self, values: Vec<f32>) {
        if self.values != values {
            if let State::Ready(node) = &mut self.state {
                node.configure(&values);
            }
            self.values = values;
        }
    }

    fn event(&mut self, event: Event) {
        if let State::Ready(node) = &mut self.state {
            node.event(event);
        }
    }

    fn process(&mut self, block: &mut Block) -> Result<(), String> {
        if block.channels > self.extension.max_channels {
            return Ok(());
        }
        if let State::Loading(created) = &self.state {
            match created.try_recv() {
                Ok(Ok(mut node)) => {
                    // The settings may have changed in the meantime.
                    node.configure(&self.values);
                    self.state = State::Ready(node);
                }
                Ok(Err(e)) => {
                    self.state = State::Failed;
                    return Err(e);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.state = State::Failed;
                    return Err("не удалось запустить".into());
                }
            }
        }
        if let State::Ready(node) = &mut self.state {
            node.process(block).inspect_err(|_| self.state = State::Failed)?;
        }
        Ok(())
    }
}

/// The nodes of one track, which are not shared with any other. So far every
/// track is mono.
pub struct Pipeline {
    /// Hears the track before any node can change it, and tells all of them
    /// whether somebody speaks.
    detector: RnNoise,
    slots: Vec<Slot>,
}

impl Pipeline {
    pub fn new(extensions: &[Active]) -> Self {
        let mut new = Self { detector: RnNoise::new(), slots: vec![] };
        new.configure(extensions);
        new
    }

    /// Nodes that stay keep their state, wherever they move.
    pub fn configure(&mut self, extensions: &[Active]) {
        let mut old = std::mem::take(&mut self.slots);
        for active in extensions {
            let Some(extension) = Extension::find(&active.id) else { continue };
            let values = extension.values(&active.values);
            let kept = old.iter().position(|s| s.extension.id == extension.id).map(|i| old.swap_remove(i));
            self.slots.push(match kept {
                Some(mut slot) => {
                    slot.configure(values);
                    slot
                }
                None => Slot::new(extension, values),
            });
        }
    }

    /// Lost if the node is off or still loading.
    pub fn message(&mut self, id: &str, message: Box<dyn Any + Send>) {
        if let Some(slot) = self.slots.iter_mut().find(|s| s.extension.id == id) {
            slot.event(Event::Message(message));
        }
    }

    pub fn stop(&mut self) {
        self.slots.iter_mut().for_each(|s| s.event(Event::Stop));
    }

    /// Waits for the nodes that load in the background.
    #[cfg(test)]
    pub fn ready(mut self) -> Self {
        for slot in &mut self.slots {
            if let State::Loading(created) = &slot.state {
                slot.state = State::Ready(created.recv().unwrap().unwrap());
            }
        }
        self
    }

    /// `failed` is called once for every node that stops working.
    pub fn process(&mut self, samples: &[f32; CHUNK], mut failed: impl FnMut(String)) -> Block {
        // Nobody would ask for it: many voices, one thread.
        let speech = if self.slots.is_empty() { 0.0 } else { self.detector.run(samples) };
        let mut block = Block::mono(*samples, speech);
        for slot in &mut self.slots {
            if let Err(e) = slot.process(&mut block) {
                failed(format!("{}: {e}", slot.extension.name));
            }
        }
        block
    }
}

/// Carries sound from the microphone's clock to the speakers' clock.
#[derive(Default)]
pub struct Monitor {
    queue: VecDeque<f32>,
    started: bool,
    ending: bool,
}

impl Monitor {
    /// 60 ms absorb the microphone delivering its samples in bursts.
    const PREFILL: usize = 6 * CHUNK;

    pub fn push(&mut self, block: &Block) {
        self.ending = !block.has(Block::MONITOR);
        if !self.ending {
            self.queue.extend(block.monitor[0]);
        }
    }

    /// Adds what the user should hear to 10 ms for the speakers.
    pub fn mix(&mut self, out: &mut [f32; CHUNK]) {
        self.started |= self.ending || self.queue.len() >= Self::PREFILL;
        if !self.started {
            return;
        }
        let n = self.queue.len().min(CHUNK);
        out.iter_mut().zip(self.queue.drain(..n)).for_each(|(o, s)| *o += s);
        // Ran dry: the sound is over, or the queue has to fill up again.
        self.started = !self.queue.is_empty();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::{GATE, RNNOISE};
    use crate::testing::{BEEPER, beeper};

    fn active(ids: &[&str]) -> Vec<Active> {
        ids.iter().map(|id| Active { id: (*id).into(), values: Default::default() }).collect()
    }

    #[test]
    fn nodes_run_in_the_chosen_order() {
        // After the gate a clip is sent; before it, the gate cuts it off.
        crate::testing::install();
        for (order, sent) in [([GATE, BEEPER], true), ([BEEPER, GATE], false)] {
            let mut p = Pipeline::new(&active(&order)).ready();
            p.message(BEEPER, Box::new("0-1"));
            assert_eq!(p.process(&[0.0; CHUNK], |e| panic!("{e}")).has(Block::ACTIVE), sent);
        }
        // Without a gate the microphone is always open.
        assert!(Pipeline::new(&active(&[])).process(&[0.0; CHUNK], |e| panic!("{e}")).has(Block::ACTIVE));
    }

    #[test]
    fn unknown_nodes_are_skipped_and_an_empty_chain_changes_nothing() {
        let input = std::array::from_fn(|i| (i as f32 * 0.1).sin() * 0.2);
        let mut p = Pipeline::new(&active(&["gone"]));
        assert_eq!(p.process(&input, |e| panic!("{e}")).samples[0], input);
        p.configure(&active(&[RNNOISE]));
        assert_ne!(p.process(&input, |e| panic!("{e}")).samples[0], input);
    }

    #[test]
    fn changes_do_not_interrupt_a_clip() {
        let mut p = Pipeline::new(&[beeper(40.0, 1.0)]).ready();
        p.message(BEEPER, Box::new("0-2"));
        let mut order = active(&[RNNOISE]);
        order.push(beeper(10.0, 1.0));
        p.configure(&order);
        assert!((p.process(&[0.0; CHUNK], |e| panic!("{e}")).samples[0][0] - 0.1).abs() < 1e-3);
    }

    #[test]
    fn the_user_hears_every_sample_once() {
        for monitor in [0.0, 1.0] {
            let mut p = Pipeline::new(&[beeper(50.0, monitor)]).ready();
            p.message(BEEPER, Box::new("0-20"));
            let (mut queue, mut heard) = (Monitor::default(), 0.0);
            for _ in 0..40 {
                queue.push(&p.process(&[0.0; CHUNK], |e| panic!("{e}")));
                let mut out = [0.0; CHUNK];
                queue.mix(&mut out);
                heard += out.iter().sum::<f32>();
            }
            assert_eq!(heard, monitor * 0.5 * 20.0 * CHUNK as f32);
        }
    }

    struct Broken;
    impl Node for Broken {
        fn process(&mut self, _: &mut Block) -> Result<(), String> {
            Err("broken".into())
        }
    }

    #[test]
    fn a_failed_node_reports_once_and_is_passed_by() {
        for created in [Err("no model".into()), Ok(Box::new(Broken) as Box<dyn Node>)] {
            let (tx, rx) = mpsc::channel();
            let extension = Extension::find(GATE).unwrap();
            let mut slot = Slot { extension, values: vec![], state: State::Loading(rx) };
            let mut block = Block::mono([0.5; CHUNK], 0.0);
            assert!(slot.process(&mut block).is_ok());
            tx.send(created).unwrap();
            let errors = (0..10).filter(|_| slot.process(&mut block).is_err()).count();
            assert_eq!(errors, 1);
            assert_eq!(block.samples[0], [0.5; CHUNK]);
        }
    }

    #[test]
    fn a_mono_node_is_left_out_of_a_stereo_track() {
        let signal = std::array::from_fn(|i| (i as f32 * 0.1).sin() * 0.2);
        for channels in [1, 2] {
            let mut slot = Slot::new(Extension::find(RNNOISE).unwrap(), vec![]);
            let mut block = Block::mono(signal, 1.0);
            block.channels = channels;
            slot.process(&mut block).unwrap();
            assert_eq!(block.samples[0] == signal, channels == 2);
        }
    }

    #[test]
    fn tracks_do_not_share_nodes() {
        let mut tracks = [(); 2].map(|()| Pipeline::new(&[beeper(50.0, 0.0)]).ready());
        tracks[0].message(BEEPER, Box::new("0-1"));
        let heard = tracks.map(|mut p| p.process(&[0.0; CHUNK], |e| panic!("{e}")).samples[0][0]);
        assert_eq!(heard, [0.5, 0.0]);
    }
}
