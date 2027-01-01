//! Runs the nodes that the sound of one source gets to: the microphone, or something
//! that somebody else sends.

use std::any::Any;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use sleep_plugin::sound::{Block, Event, Node, Samples, Source};

use crate::CHUNK;
use crate::delay::{BINS, loudness};
use crate::extension::Extension;
use crate::graph::{self, Graph, Port, Track, Wire};
use crate::nodes::RnNoise;

type Created = Result<Box<dyn Node>, String>;

const SILENCE: Samples = [0.0; CHUNK];

pub fn peak(samples: &Samples) -> f32 {
    samples.iter().fold(0.0, |peak, s| peak.max(s.abs()))
}

/// Opens at once and closes 300 ms late, so that word endings are not clipped.
#[derive(Default)]
pub struct Hold(u32);

impl Hold {
    pub const BLOCKS: u32 = 30;

    pub fn open(&mut self, now: bool) -> bool {
        self.0 = if now { Self::BLOCKS } else { self.0.saturating_sub(1) };
        self.0 > 0
    }
}

enum State {
    /// Nodes may be slow to create, so that happens on a thread of its own.
    Loading(mpsc::Receiver<Created>),
    Ready(Box<dyn Node>),
    /// The signal passes by. With the error until it is told.
    Failed(Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Loading,
    Running,
    Failed,
}

/// What a node did with the last block.
#[derive(Clone, Copy, Default)]
pub struct Probe {
    pub took: Duration,
    /// The loudest sample of all inputs, and of all outputs.
    pub input: f32,
    pub output: f32,
    /// Loudness of the first input and the first output, to tell the delay from.
    pub heard: [[f32; BINS]; 2],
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
    /// The last block at its first input.
    taken: Samples,
    probe: Probe,
}

impl Slot {
    fn new(id: &str, extension: &'static Extension, source: Source, values: Vec<f32>) -> Self {
        let (tx, rx) = mpsc::channel();
        // If the thread does not start, `tx` is dropped, which is an error, too.
        let _ = std::thread::Builder::new().name("audio-node".into()).spawn(move || tx.send(extension.create(source)));
        Self {
            id: id.into(),
            extension,
            values,
            state: State::Loading(rx),
            inputs: vec![],
            first: 0,
            taken: SILENCE,
            probe: Probe::default(),
        }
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
    source: Source,
    /// Hears the source before any node can change it, and tells all of them
    /// whether somebody speaks.
    detector: RnNoise,
    /// In an order in which every node comes after those it hears. Only those that
    /// can be heard, or that listen.
    slots: Vec<Slot>,
    /// Every output of every node.
    sounds: Vec<Samples>,
    /// Where the first outputs of the [source](Track::source) are.
    source_at: Vec<usize>,
    /// How likely the last block was speech.
    pub speech: f32,
    detected: Duration,
    /// Has run since the probes were last taken.
    ran: bool,
}

impl Pipeline {
    /// Without any nodes yet.
    pub fn new(track: Track, source: Source) -> Self {
        Self {
            track,
            source,
            detector: RnNoise::new(),
            slots: vec![],
            sounds: vec![],
            source_at: vec![],
            speech: 0.0,
            detected: Duration::ZERO,
            ran: false,
        }
    }

    /// Nodes that stay keep their state, wherever they move.
    pub fn configure(&mut self, graph: &Graph) {
        let plan = Plan::new(self.track, graph);
        let mut old = std::mem::take(&mut self.slots);
        let mut firsts = vec![];
        let mut size = 0;
        for (_, extension) in &plan.order {
            firsts.push(size);
            size += extension.outputs.len();
        }
        let place = |port: &Port| {
            let node = plan.order.iter().position(|(s, _)| s.id == port.node)?;
            Some(firsts[node] + port.number as usize)
        };
        let feeds = |node: &str, input: u32| plan.feeds(node, input).into_iter().filter_map(place).collect::<Vec<_>>();
        for ((wired, extension), first) in plan.order.iter().zip(&firsts) {
            let values = extension.values(&wired.values);
            let kept = old
                .iter()
                .position(|s| *s.id == wired.id && s.extension.id == extension.id)
                .map(|i| old.swap_remove(i));
            let mut slot = match kept {
                Some(mut slot) => {
                    slot.configure(values);
                    slot
                }
                None => Slot::new(&wired.id, extension, self.source, values),
            };
            slot.inputs = (0..extension.inputs.len() as u32).map(|i| feeds(&wired.id, i)).collect();
            slot.first = *first;
            self.slots.push(slot);
        }
        let source = self.track.source();
        self.source_at = self.slots.iter().filter(|s| s.extension.id == source).map(|s| s.first).collect();
        self.sounds.clear();
        self.sounds.resize(size, SILENCE);
    }

    /// Gives all nodes time to load.
    pub fn wait(&mut self, patience: Duration) {
        self.slots.iter_mut().for_each(|s| s.wait(patience));
    }

    /// Lost if the node is off, not connected, or still loading.
    pub fn message(&mut self, id: &str, message: Box<dyn Any + Send>) {
        // They cannot be told apart by the plugin, and rarely is there more than one.
        if let Some(slot) = self.slots.iter_mut().find(|s| s.extension.id == id) {
            slot.event(Event::Message(message));
        }
    }

    pub fn stop(&mut self) {
        self.slots.iter_mut().for_each(|s| s.event(Event::Stop));
    }

    /// The last block at this exit. `None` if nothing is wired to it.
    pub fn exit(&self, id: &str) -> Option<&Samples> {
        self.slots.iter().find(|s| *s.id == *id).map(|s| &s.taken)
    }

    /// `sound` is what the source brings, one for each of its outputs, if that is not up to
    /// its node. `volume` is that of the [`Block`]s. `failed` is called once for every node that
    /// stops working.
    pub fn process(&mut self, sound: &[Samples], volume: f32, mut failed: impl FnMut(String)) {
        // Sources come first, so they are heard before any other node changes that.
        let mut heard = None;
        for slot in &mut self.slots {
            let is_source = slot.extension.inputs.is_empty();
            if !is_source && heard.is_none() {
                let start = Instant::now();
                self.speech = self.detector.run(&sum(&self.sounds, &self.source_at));
                heard = Some(start.elapsed());
            }
            // Nodes hear only those before them.
            let (before, own) = self.sounds.split_at_mut(slot.first);
            let mut inputs = [SILENCE; sleep_plugin::sound::MAX_PORTS];
            inputs.iter_mut().zip(&slot.inputs).for_each(|(input, from)| *input = sum(before, from));
            let inputs = &inputs[..slot.inputs.len()];
            let outputs = &mut own[..slot.extension.outputs.len()];
            outputs.fill(SILENCE);
            if slot.extension.id == self.track.source() {
                outputs.iter_mut().zip(sound).for_each(|(o, s)| *o = *s);
            }
            let start = Instant::now();
            let result = slot.process(&mut Block { inputs, outputs: &mut *outputs, speech: self.speech, volume });
            let took = start.elapsed();
            if let Some(e) = result {
                failed(format!("{}: {e}", slot.extension.name));
            }
            slot.taken = inputs.first().copied().unwrap_or(SILENCE);
            let loudest = |sounds: &[Samples]| sounds.iter().map(peak).fold(0.0, f32::max);
            let heard = [inputs.first(), outputs.first()].map(|s| s.map_or([0.0; BINS], loudness));
            slot.probe = Probe { took, input: loudest(inputs), output: loudest(outputs), heard };
        }
        self.detected = heard.unwrap_or_default();
        self.ran = true;
    }

    pub fn is_loading(&self) -> bool {
        self.slots.iter().any(|s| matches!(s.state, State::Loading(_)))
    }

    /// Whether it has run since this was asked last.
    pub fn take_ran(&mut self) -> bool {
        std::mem::take(&mut self.ran)
    }

    /// Of the last block, for every node that runs.
    pub fn probes(&self) -> impl Iterator<Item = (&Arc<str>, &'static Extension, Health, &Probe)> {
        self.slots.iter().map(|slot| {
            let health = match slot.state {
                State::Loading(_) => Health::Loading,
                State::Ready(_) => Health::Running,
                State::Failed(_) => Health::Failed,
            };
            (&slot.id, slot.extension, health, &slot.probe)
        })
    }

    /// How long the search for speech took in the last block.
    pub fn detected(&self) -> Duration {
        self.detected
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
    wires: Vec<&'a Wire>,
    order: Vec<(&'a graph::Slot, &'static Extension)>,
}

impl<'a> Plan<'a> {
    fn new(track: Track, graph: &'a Graph) -> Self {
        // Those that bring sound of their own do it once, with the microphone.
        let brings = |s: &&graph::Slot| {
            let of = Track::ALL.into_iter().find(|t| t.source() == s.kind()).unwrap_or(Track::Microphone);
            s.extension().is_some_and(|e| e.inputs.is_empty()) && of == track
        };
        let live = graph.after(graph.nodes.iter().filter(brings).map(|s| s.id.as_str()));
        let wires = graph.wires.iter().filter(|w| live.contains(&w.from.node.as_str())).collect();
        let mut new = Self { graph, wires, order: vec![] };
        for slot in &graph.nodes {
            let listens = new.running(&slot.id).is_some_and(|e| e.outputs.is_empty());
            if listens && new.wires.iter().any(|w| w.to.node == slot.id) {
                new.visit(&slot.id);
            }
        }
        new.order.sort_by_key(|(_, e)| !e.inputs.is_empty());
        new
    }

    fn running(&self, node: &str) -> Option<&'static Extension> {
        self.graph.slot(node).filter(|s| s.on).and_then(graph::Slot::extension)
    }

    /// The outputs that are heard at an input. Nodes that do not run let through.
    fn feeds(&self, node: &str, input: u32) -> Vec<&'a Port> {
        let mut feeds = vec![];
        for wire in self.wires.iter().filter(|w| w.to.node == node && w.to.number == input) {
            if self.running(&wire.from.node).is_some() {
                feeds.push(&wire.from);
            } else {
                feeds.extend(self.feeds(&wire.from.node, wire.from.number));
            }
        }
        feeds
    }

    /// There are no circles among the wires.
    fn visit(&mut self, node: &str) {
        let Some(slot) = self.graph.slot(node).filter(|s| s.on) else { return };
        let Some(extension) = slot.extension() else { return };
        if self.order.iter().any(|(s, _)| s.id == node) {
            return;
        }
        for input in 0..extension.inputs.len() as u32 {
            self.feeds(node, input).into_iter().for_each(|port| self.visit(&port.node));
        }
        self.order.push((slot, extension));
    }
}
