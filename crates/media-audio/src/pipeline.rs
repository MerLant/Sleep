//! Runs the nodes that the sound of one source gets to: the microphone, or something
//! that somebody else sends.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use sleep_plugin::sound::{Block, Event, Node, Samples, Source};

use crate::CHUNK;
use crate::delay::{BINS, loudness};
use crate::extension::Extension;
use crate::graph::{self, ENDS, Graph, Port, Track, Wire};
use crate::nodes::RnNoise;

type Created = Result<Box<dyn Node>, String>;

const SILENCE: Samples = [0.0; CHUNK];

/// Whether there is anything to hear, at more than -100 dB.
pub fn audible(samples: &Samples) -> bool {
    samples.iter().any(|s| s.abs() > 1e-5)
}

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
    /// Plugins may be slow to create, so they do it on a thread of their own.
    Loading(mpsc::Receiver<Created>),
    Ready(Box<dyn Node>),
    /// The signal passes by.
    Failed,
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
    probe: Probe,
}

impl Slot {
    fn new(id: &str, extension: &'static Extension, source: Source, values: Vec<f32>) -> Self {
        let create = {
            let values = values.clone();
            move || {
                extension.create(source).map(|mut node| {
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
        Self { id: id.into(), extension, values, state, inputs: vec![], first: 0, probe: Probe::default() }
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

    /// While the node loads, and after it has failed, its inputs go to its outputs.
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let result = self.try_process(block);
        if !matches!(self.state, State::Ready(_)) {
            block.outputs.fill(SILENCE);
            block.outputs.iter_mut().zip(block.inputs).for_each(|(o, i)| *o = *i);
        }
        result
    }

    fn try_process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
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

/// 10 ms as they reach the end.
pub struct Output {
    /// At [`graph::VOICE`].
    pub voice: Samples,
    /// At [`graph::SOUNDS`].
    pub sounds: Samples,
    /// At [`graph::SPEAKERS`].
    pub speakers: Samples,
    pub speech: f32,
}

/// The nodes of one source, which are not shared with any other.
pub struct Pipeline {
    track: Track,
    source: Source,
    /// Hears the source before any node can change it, and tells all of them
    /// whether somebody speaks.
    detector: RnNoise,
    /// Somebody asks for it even without nodes.
    pub detect: bool,
    /// In an order in which every node comes after those it hears. Only those that
    /// can be heard, or that listen.
    slots: Vec<Slot>,
    /// What is heard at the [`ENDS`].
    ends: [Vec<usize>; 3],
    /// The source, then every output of every node.
    sounds: Vec<Samples>,
    /// Whether to keep the probes. Costs a little.
    pub probing: bool,
    detected: Duration,
    /// Has run since the probes were last taken.
    ran: bool,
}

impl Pipeline {
    pub fn new(track: Track, source: Source, graph: &Graph, detect: bool) -> Self {
        let mut new = Self {
            track,
            source,
            detector: RnNoise::new(),
            detect,
            slots: vec![],
            ends: Default::default(),
            sounds: vec![],
            probing: false,
            detected: Duration::ZERO,
            ran: false,
        };
        new.configure(graph);
        new
    }

    /// Nodes that stay keep their state, wherever they move.
    pub fn configure(&mut self, graph: &Graph) {
        let plan = Plan::new(self.track, graph);
        let mut old = std::mem::take(&mut self.slots);
        let mut firsts = vec![];
        let mut size = 1;
        for (_, extension) in &plan.order {
            firsts.push(size);
            size += extension.outputs.len();
        }
        let place = |port: &Port| {
            if port.node == self.track.source() {
                return Some(0);
            }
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
        self.ends = ENDS.map(|end| feeds(end, 0));
        self.sounds.clear();
        self.sounds.resize(size, SILENCE);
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

    /// Whether anything is wired to [`graph::VOICE`].
    pub fn has_voice(&self) -> bool {
        !self.ends[0].is_empty()
    }

    /// `failed` is called once for every node that stops working.
    pub fn process(&mut self, samples: &Samples, mut failed: impl FnMut(String)) -> Output {
        // Nobody would ask for it: many voices, one thread.
        let start = Instant::now();
        let listens = self.detect || !self.slots.is_empty();
        let speech = if listens { self.detector.run(samples) } else { 0.0 };
        self.detected = if listens { start.elapsed() } else { Duration::ZERO };
        self.sounds[0] = *samples;
        for slot in &mut self.slots {
            // Nodes hear only those before them.
            let (before, own) = self.sounds.split_at_mut(slot.first);
            let mut inputs = [SILENCE; sleep_plugin::sound::MAX_PORTS];
            inputs.iter_mut().zip(&slot.inputs).for_each(|(input, from)| *input = sum(before, from));
            let inputs = &inputs[..slot.inputs.len()];
            let outputs = &mut own[..slot.extension.outputs.len()];
            outputs.fill(SILENCE);
            let start = Instant::now();
            let result = slot.process(&mut Block { inputs, outputs: &mut *outputs, speech });
            let took = start.elapsed();
            if let Err(e) = result {
                failed(format!("{}: {e}", slot.extension.name));
            }
            if self.probing {
                let loudest = |sounds: &[Samples]| sounds.iter().map(peak).fold(0.0, f32::max);
                let heard = [inputs.first(), outputs.first()].map(|s| s.map_or([0.0; BINS], loudness));
                slot.probe = Probe { took, input: loudest(inputs), output: loudest(outputs), heard };
            }
        }
        self.ran = true;
        let [voice, sounds, speakers] = self.ends.each_ref().map(|from| sum(&self.sounds, from));
        Output { voice, sounds, speakers, speech }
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
                State::Failed => Health::Failed,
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
    source: &'static str,
    /// Those that this source gets to.
    wires: Vec<&'a Wire>,
    order: Vec<(&'a graph::Slot, &'static Extension)>,
}

impl<'a> Plan<'a> {
    fn new(track: Track, graph: &'a Graph) -> Self {
        let brings =
            |s: &&graph::Slot| track == Track::Microphone && s.extension().is_some_and(|e| e.inputs.is_empty());
        let brought = graph.nodes.iter().filter(brings).map(|s| s.id.as_str());
        let live = graph.after(std::iter::once(track.source()).chain(brought));
        let wires = graph.wires.iter().filter(|w| live.contains(&w.from.node.as_str())).collect();
        let mut new = Self { graph, source: track.source(), wires, order: vec![] };
        for end in ENDS {
            new.visit_feeds(end, 0);
        }
        for slot in &graph.nodes {
            let listens = new.running(&slot.id).is_some_and(|e| e.outputs.is_empty());
            if listens && new.wires.iter().any(|w| w.to.node == slot.id) {
                new.visit(&slot.id);
            }
        }
        new
    }

    fn running(&self, node: &str) -> Option<&'static Extension> {
        self.graph.slot(node).filter(|s| s.on).and_then(graph::Slot::extension)
    }

    /// The outputs that are heard at an input. Nodes that do not run let through.
    fn feeds(&self, node: &str, input: u32) -> Vec<&'a Port> {
        let mut feeds = vec![];
        for wire in self.wires.iter().filter(|w| w.to.node == node && w.to.number == input) {
            if wire.from.node == self.source || self.running(&wire.from.node).is_some() {
                feeds.push(&wire.from);
            } else {
                feeds.extend(self.feeds(&wire.from.node, wire.from.number));
            }
        }
        feeds
    }

    fn visit_feeds(&mut self, node: &str, input: u32) {
        for port in self.feeds(node, input) {
            self.visit(&port.node);
        }
    }

    /// There are no circles among the wires.
    fn visit(&mut self, node: &str) {
        let Some(slot) = self.graph.slot(node).filter(|s| s.on) else { return };
        let Some(extension) = slot.extension() else { return };
        if self.order.iter().any(|(s, _)| s.id == node) {
            return;
        }
        for input in 0..extension.inputs.len() as u32 {
            self.visit_feeds(node, input);
        }
        self.order.push((slot, extension));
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

    /// `None` when there is nothing more to hear.
    pub fn push(&mut self, samples: Option<&Samples>) {
        self.ending = samples.is_none();
        if let Some(samples) = samples {
            self.queue.extend(samples);
        }
        // The clocks are not equally fast, and the user may listen for hours.
        if self.queue.len() > 4 * Self::PREFILL {
            self.queue.drain(..self.queue.len() - Self::PREFILL);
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
