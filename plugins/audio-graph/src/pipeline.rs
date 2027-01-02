//! Runs the audio nodes for one source. Pure DSP runner: no network packets, no mute/deafen.

use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use sleep_audio_common::{Block, CHUNK, Node, Ran, Role, Samples, Source, Track};

use crate::extension::{Extension, Registry};
use crate::graph::Graph;

type Created = Result<Box<dyn Node>, String>;

const SILENCE: Samples = [0.0; CHUNK];

enum State {
    Loading(mpsc::Receiver<Created>),
    Ready(Box<dyn Node>),
    Failed(Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Health {
    Running,
    Loading,
    Failed,
}

struct Slot {
    id: Arc<str>,
    extension: Arc<Extension>,
    values: Vec<f32>,
    state: State,
    inputs: Vec<Vec<usize>>,
    first: usize,
}

impl State {
    fn load(extension: Arc<Extension>, source: Source) -> Self {
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new().name("audio-node".into()).spawn(move || tx.send(extension.create(source)));
        Self::Loading(rx)
    }
}

impl Slot {
    fn wait(&mut self, patience: Duration) {
        let State::Loading(coming) = &self.state else { return };
        self.state = match coming.recv_timeout(patience) {
            Ok(Ok(mut node)) => {
                node.configure(&self.values);
                State::Ready(node)
            }
            Ok(Err(e)) => State::Failed(Some(e)),
            Err(RecvTimeoutError::Timeout) => return,
            Err(RecvTimeoutError::Disconnected) => State::Failed(Some("failed to start".into())),
        };
    }

    fn process(&mut self, block: &mut Block<'_>) -> Option<String> {
        self.wait(Duration::ZERO);
        if let State::Ready(node) = &mut self.state {
            match node.process(block) {
                Ok(()) => return None,
                Err(e) => self.state = State::Failed(Some(e)),
            }
        }
        block.outputs.fill(SILENCE);
        block.outputs.iter_mut().zip(block.inputs).for_each(|(o, i)| *o = *i);
        if let State::Failed(e) = &mut self.state { e.take() } else { None }
    }
}

pub struct Pipeline {
    pub track: Track,
    pub source: Source,
    slots: Vec<Slot>,
    sounds: Vec<Samples>,
    pub ran: Option<Vec<Ran>>,
}

impl Pipeline {
    pub fn new(track: Track, source: Source) -> Self {
        Self { track, source, slots: vec![], sounds: vec![], ran: None }
    }

    pub fn configure(&mut self, graph: &Graph, reg: &Registry) {
        let track = self.track;
        let sources = graph.nodes.iter().filter_map(|s| {
            let e = s.extension(reg)?;
            let of = if let Role::Input(t, _) = e.role { t } else { Track::Microphone };
            (s.on && e.inputs.is_empty() && of == track).then_some(s.id.as_str())
        });
        let live = graph.after(sources);
        let old = std::mem::take(&mut self.slots);
        self.sounds.clear();
        let mut plan = Plan { graph, reg, live, old, pipeline: self };
        for slot in &graph.nodes {
            let Some(e) = slot.extension(reg).filter(|e| slot.on && e.outputs.is_empty()) else { continue };
            if track != Track::Microphone && matches!(e.role, Role::Exit(_)) {
                continue;
            }
            if plan.live.contains(&slot.id.as_str()) {
                plan.visit(&slot.id);
            }
        }
        self.slots.sort_by_key(|s| !s.extension.inputs.is_empty());
    }

    pub fn process(&mut self, played: &Samples, next_played: &mut Samples, mut failed: impl FnMut(String)) {
        for slot in &mut self.slots {
            let (before, own) = self.sounds.split_at_mut(slot.first);
            let is_playback = matches!(slot.extension.role, Role::Playback);
            let inputs: Vec<_> = slot.inputs.iter().map(|from| sum(before, from)).collect();
            let outputs = &mut own[..slot.extension.outputs.len()];
            outputs.fill(SILENCE);
            let start = self.ran.as_ref().map(|_| Instant::now());
            let slot_id = slot.id.clone();
            let mut block = Block {
                played: if is_playback { SILENCE } else { *played },
                slot: &slot_id,
                ..Block::new(&inputs, outputs)
            };
            let result = slot.process(&mut block);
            let took = start.map(|time| time.elapsed()).unwrap_or_default();
            if is_playback && result.is_none() && matches!(slot.state, State::Ready(_)) {
                next_played.iter_mut().zip(block.played).for_each(|(sum, s)| *sum += s);
            }
            if let Some(e) = result {
                failed(format!("{}: {e}", slot.extension.name));
            }
            if let Some(ran) = self.ran.as_mut().filter(|_| matches!(slot.state, State::Ready(_))) {
                let (node, role) = (slot.id.clone(), slot.extension.role);
                ran.push(Ran { node, role, took, inputs, outputs: outputs.to_vec() });
            }
        }
    }

    pub fn health(&self) -> impl Iterator<Item = (&Arc<str>, Health)> {
        self.slots.iter().map(|slot| {
            let health = match slot.state {
                State::Loading(_) => Health::Loading,
                State::Ready(_) => Health::Running,
                State::Failed(_) => Health::Failed,
            };
            (&slot.id, health)
        })
    }
}

fn sum(sounds: &[Samples], from: &[usize]) -> Samples {
    match from {
        [] => SILENCE,
        [one] => sounds[*one],
        many => std::array::from_fn(|n| many.iter().map(|i| sounds[*i][n]).sum()),
    }
}

struct Plan<'a> {
    graph: &'a Graph,
    reg: &'a Registry,
    live: Vec<&'a str>,
    old: Vec<Slot>,
    pipeline: &'a mut Pipeline,
}

impl Plan<'_> {
    fn visit(&mut self, node: &str) -> Option<usize> {
        if let Some(slot) = self.pipeline.slots.iter().find(|s| &*s.id == node) {
            return Some(slot.first);
        }
        let wired = self.graph.slot(node).filter(|s| s.on)?;
        let extension = wired.extension(self.reg)?;
        let inputs = (0..extension.inputs.len() as u32).map(|i| self.feeds(node, i)).collect();
        let values = extension.values(&wired.values);
        let same = |s: &Slot| &*s.id == node && s.extension.id == extension.id;
        let (id, state) = if let Some(i) = self.old.iter().position(same) {
            let mut slot = self.old.swap_remove(i);
            if slot.values != values
                && let State::Ready(node) = &mut slot.state
            {
                node.configure(&values);
            }
            (slot.id, slot.state)
        } else {
            (node.into(), State::load(extension.clone(), self.pipeline.source))
        };
        let first = self.pipeline.sounds.len();
        self.pipeline.sounds.resize(first + extension.outputs.len(), SILENCE);
        self.pipeline.slots.push(Slot { id, extension, values, state, inputs, first });
        Some(first)
    }

    fn feeds(&mut self, node: &str, input: u32) -> Vec<usize> {
        let mut feeds = vec![];
        for wire in &self.graph.wires {
            if wire.to.node != node || wire.to.number != input || !self.live.contains(&wire.from.node.as_str()) {
                continue;
            }
            let from = &wire.from;
            if let Some(first) = self.visit(&from.node) {
                feeds.push(first + from.number as usize);
            } else {
                feeds.extend(self.feeds(&from.node, from.number));
            }
        }
        feeds
    }
}
