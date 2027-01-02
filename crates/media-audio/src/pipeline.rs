//! Runs the nodes that the sound of one source gets to: the microphone, or something
//! that somebody else sends.

use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use sleep_plugin::sound::{Block, Node, Packet, Ran, Role, Samples, Source};

use crate::CHUNK;
use crate::extension::Extension;
use crate::graph::{Graph, Track};

type Created = Result<Box<dyn Node>, String>;

const SILENCE: Samples = [0.0; CHUNK];

enum State {
    /// Nodes may be slow to create, so that happens on a thread of its own.
    Loading(mpsc::Receiver<Created>),
    Ready(Box<dyn Node>),
    /// The signal passes by. With the error until it is told.
    Failed(Option<String>),
}

/// From good to bad.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Health {
    Running,
    Loading,
    Failed,
}

struct Slot {
    id: Arc<str>,
    extension: &'static Extension,
    values: Vec<f32>,
    state: State,
    /// For every input, where in [`Pipeline::sounds`] its sound comes from.
    inputs: Vec<Vec<usize>>,
    /// Where the first of its outputs is.
    first: usize,
    voice: bool,
}

impl State {
    fn load(extension: &'static Extension, source: Source) -> Self {
        let (tx, rx) = mpsc::channel();
        // If the thread does not start, `tx` is dropped, which is an error, too.
        let _ = std::thread::Builder::new().name("audio-node".into()).spawn(move || tx.send(extension.create(source)));
        Self::Loading(rx)
    }
}

impl Slot {
    /// Gives it time to load.
    fn wait(&mut self, patience: Duration) {
        let State::Loading(coming) = &self.state else { return };
        self.state = match coming.recv_timeout(patience) {
            Ok(Ok(mut node)) => {
                node.configure(&self.values);
                State::Ready(node)
            }
            Ok(Err(e)) => State::Failed(Some(e)),
            Err(RecvTimeoutError::Timeout) => return,
            Err(RecvTimeoutError::Disconnected) => State::Failed(Some("не удалось запустить".into())),
        };
    }

    /// While the node loads, and after it has failed, its inputs go to its outputs. Returns an
    /// error once.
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

/// The nodes of one source, which are not shared with any other.
pub struct Pipeline {
    pub track: Track,
    pub speaking: bool,
    pub source: Source,
    /// In an order in which every node comes after those it hears. Only those that
    /// can be heard, or that listen.
    slots: Vec<Slot>,
    /// Every output of every node.
    sounds: Vec<Samples>,
    /// What the nodes do is added to this, if anybody wants to know.
    pub ran: Option<Vec<Ran>>,
}

impl Pipeline {
    /// Without any nodes yet.
    pub fn new(track: Track, source: Source) -> Self {
        Self { track, source, speaking: false, slots: vec![], sounds: vec![], ran: None }
    }

    /// Nodes that stay keep their state, wherever they move.
    pub fn configure(&mut self, graph: &Graph) {
        let track = self.track;
        let sources = graph.nodes.iter().filter_map(|s| {
            let e = s.extension()?;
            let of = if let Role::Input(t, _) = e.role { t } else { Track::Microphone };
            (s.on && e.inputs.is_empty() && of == track).then_some(s.id.as_str())
        });
        let live = graph.after(sources);
        let old = std::mem::take(&mut self.slots);
        self.sounds.clear();
        let mut plan = Plan { graph, live, old, pipeline: self };
        for slot in &graph.nodes {
            let Some(e) = slot.extension().filter(|e| slot.on && e.outputs.is_empty()) else { continue };
            // Nobody is sent back.
            if track != Track::Microphone && matches!(e.role, Role::Exit(_)) {
                continue;
            }
            if plan.live.contains(&slot.id.as_str()) {
                plan.visit(&slot.id);
            }
        }
        self.slots.sort_by_key(|s| !s.extension.inputs.is_empty());
    }

    /// Gives all nodes time to load.
    pub fn wait(&mut self, patience: Duration) {
        self.slots.iter_mut().for_each(|s| s.wait(patience));
    }

    /// Returns what the exits send. `packets` are for the source; nothing of that gets further if
    /// it is `muted`. When `deafened`, playback nodes receive silence. `played` is what all
    /// playback nodes sent to devices in the previous tick; anything played by playback nodes in
    /// this tick is added into `next_played`. `failed` is called once for every node that stops
    /// working.
    pub fn process(
        &mut self,
        packets: &[Packet],
        muted: bool,
        deafened: bool,
        note: &str,
        played: &Samples,
        next_played: &mut Samples,
        mut failed: impl FnMut(String),
    ) -> Vec<(Arc<str>, Packet)> {
        let mut sent = vec![];
        for slot in &mut self.slots {
            // Nodes hear only those before them.
            let (before, own) = self.sounds.split_at_mut(slot.first);
            let is_playback = matches!(slot.extension.role, Role::Playback);
            let mut inputs: Vec<_> = slot.inputs.iter().map(|from| sum(before, from)).collect();
            if deafened && is_playback {
                inputs.fill(SILENCE);
            }
            let outputs = &mut own[..slot.extension.outputs.len()];
            outputs.fill(SILENCE);
            let is_ours = matches!(slot.extension.role, Role::Input(t,_) if t==self.track);
            let packets = if is_ours { packets.to_vec() } else { vec![] };
            let start = self.ran.as_ref().map(|_| Instant::now());
            let mut block = Block {
                note,
                packets,
                played: if is_playback { SILENCE } else { *played },
                ..Block::new(&inputs, outputs)
            };
            let result = slot.process(&mut block);
            self.speaking |= result.is_none() && slot.voice && block.speaking;
            let took = start.map(|time| time.elapsed()).unwrap_or_default();
            if muted && is_ours {
                block.outputs.fill(SILENCE);
            }
            if is_playback && result.is_none() && matches!(slot.state, State::Ready(_)) {
                next_played.iter_mut().zip(block.played).for_each(|(sum, s)| *sum += s);
            }
            if matches!(slot.extension.role, Role::Exit(_)) {
                sent.extend(block.packets.into_iter().map(|p| (slot.id.clone(), p)));
            }
            if let Some(e) = result {
                failed(format!("{}: {e}", slot.extension.name));
            }
            if let Some(ran) = self.ran.as_mut().filter(|_| matches!(slot.state, State::Ready(_))) {
                let (node, role) = (slot.id.clone(), slot.extension.role);
                ran.push(Ran { node, role, took, inputs, outputs: outputs.to_vec() });
            }
        }
        sent
    }

    pub fn is_loading(&self) -> bool {
        self.slots.iter().any(|s| matches!(s.state, State::Loading(_)))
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

/// Which nodes run, and in which order.
struct Plan<'a> {
    graph: &'a Graph,
    /// Those that this source gets to.
    live: Vec<&'a str>,
    old: Vec<Slot>,
    pipeline: &'a mut Pipeline,
}

impl Plan<'_> {
    /// Build upstream slots first so their output offsets are already known.
    fn visit(&mut self, node: &str) -> Option<usize> {
        if let Some(slot) = self.pipeline.slots.iter().find(|s| &*s.id == node) {
            return Some(slot.first);
        }
        let wired = self.graph.slot(node).filter(|s| s.on)?;
        let extension = wired.extension()?;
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
            (node.into(), State::load(extension, self.pipeline.source))
        };
        let first = self.pipeline.sounds.len();
        let voice = match extension.role {
            Role::Exit(_) => self.graph.note(node).is_empty(),
            _ => self.pipeline.track != Track::Streams,
        };
        self.pipeline.sounds.resize(first + extension.outputs.len(), SILENCE);
        self.pipeline.slots.push(Slot { id, extension, values, state, inputs, first, voice });
        Some(first)
    }

    /// Missing and disabled nodes pass each input through to the matching output.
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
