//! Runs the nodes that the sound of one source gets to: the microphone, or something
//! that somebody else sends.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use sleep_plugin::{Block, Event, Node, Samples, Source};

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
    detect: bool,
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
        new.configure(graph, detect);
        new
    }

    /// Nodes that stay keep their state, wherever they move.
    pub fn configure(&mut self, graph: &Graph, detect: bool) {
        self.detect = detect;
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
        let feeds = |node: &str, input: u32| plan.feeds(node, input).iter().filter_map(place).collect::<Vec<_>>();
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
            let mut inputs = [SILENCE; sleep_plugin::MAX_PORTS];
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
    wires: Vec<Wire>,
    order: Vec<(&'a graph::Slot, &'static Extension)>,
}

impl<'a> Plan<'a> {
    fn new(track: Track, graph: &'a Graph) -> Self {
        let checked = Graph { wires: graph.checked(), nodes: graph.nodes.clone() };
        let brings =
            |s: &&graph::Slot| track == Track::Microphone && s.extension().is_some_and(|e| e.inputs.is_empty());
        let brought = checked.nodes.iter().filter(brings).map(|s| s.id.as_str());
        let live = checked.after(std::iter::once(track.source()).chain(brought));
        let wires = checked.wires.iter().filter(|w| live.contains(&w.from.node.as_str())).cloned().collect();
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
    fn feeds(&self, node: &str, input: u32) -> Vec<Port> {
        let mut feeds = vec![];
        for wire in self.wires.iter().filter(|w| w.to.node == node && w.to.number == input) {
            if wire.from.node == self.source || self.running(&wire.from.node).is_some() {
                feeds.push(wire.from.clone());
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
        let (Some(extension), Some(slot)) = (self.running(node), self.graph.slot(node)) else { return };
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::{CLARITY, RNNOISE};
    use crate::graph::Slot as Wired;
    use crate::testing::{BEEPER, HEARD, LISTENER, MIXER, beeper, slot};

    const MIC: Track = Track::Microphone;

    fn pipeline(graph: &Graph) -> Pipeline {
        Pipeline::new(MIC, Source::Microphone, graph, false).ready()
    }

    fn chain(nodes: impl IntoIterator<Item = Wired>) -> Graph {
        Graph::chain(MIC, nodes)
    }

    fn connect(graph: &mut Graph, wire: &str) {
        graph.connect(Wire::try_from(wire.to_owned()).unwrap()).unwrap();
    }

    fn run(p: &mut Pipeline, input: f32) -> Output {
        p.process(&[input; CHUNK], |e| panic!("{e}"))
    }

    fn sine() -> Samples {
        std::array::from_fn(|i| (i as f32 * 0.1).sin() * 0.2)
    }

    #[test]
    fn a_source_is_heard_where_it_is_wired_to() {
        // Beside the voice, as usual.
        let mut g = chain([beeper(50.0)]);
        let mut p = pipeline(&g);
        p.message(BEEPER, Box::new("0-1"));
        let out = run(&mut p, 0.1);
        assert_eq!((out.voice[0], out.sounds[0], out.speakers[0]), (0.1, 0.5, 0.0));
        // In the voice as well, until the user pulls out both wires.
        connect(&mut g, "beeper:0 > out:0");
        p.configure(&g, false);
        p.message(BEEPER, Box::new("0-9"));
        let out = run(&mut p, 0.1);
        assert_eq!((out.voice[0], out.sounds[0]), (0.6, 0.5));
        g.wires.retain(|w| !w.touches(BEEPER));
        p.configure(&g, false);
        assert_eq!(p.probes().count(), 0);
        assert!(p.has_voice());
        assert_eq!(run(&mut p, 0.1).sounds[0], 0.0);
    }

    #[test]
    fn branches_meet_in_a_node_with_two_inputs() {
        let mut g = chain([slot(MIXER), beeper(50.0)]);
        connect(&mut g, "beeper:0 > mixer:1");
        connect(&mut g, "in:0 > mixer:1");
        let mut p = pipeline(&g);
        p.message(BEEPER, Box::new("0-1"));
        // The mixer comes last, though it was first in the list.
        assert_eq!(p.probes().map(|(id, ..)| &**id).collect::<Vec<_>>(), [BEEPER, MIXER]);
        assert!((run(&mut p, 0.1).voice[0] - (0.1 + 2.0 * (0.5 + 0.1))).abs() < 1e-6);
    }

    #[test]
    fn a_listener_hears_its_place_and_changes_nothing() {
        let mut g = chain([slot(MIXER), slot(LISTENER)]);
        connect(&mut g, "in:0 > mixer:1");
        let who = Source::Voice(-1);
        let heard = || HEARD.lock().unwrap().iter().find(|(s, _)| *s == who).unwrap().1;
        let mut p = Pipeline::new(MIC, who, &g, false).ready();
        assert!((run(&mut p, 0.1).voice[0] - 0.3).abs() < 1e-6 && (heard() - 0.3).abs() < 1e-6);
        g.put_into(LISTENER, &Wire::try_from("in:0 > mixer:0".to_owned()).unwrap());
        p.configure(&g, false);
        assert!((run(&mut p, 0.1).voice[0] - 0.3).abs() < 1e-6 && (heard() - 0.1).abs() < 1e-6);
    }

    #[test]
    fn everybody_goes_through_copies_of_the_nodes_they_reach() {
        let mut g = chain([slot(CLARITY), slot(LISTENER), beeper(50.0)]);
        for wire in ["people:0 > listener:0", "people_sounds:0 > listener:0", "beeper:0 > speakers:0"] {
            connect(&mut g, wire);
        }
        let sources = [
            (MIC, Source::Microphone, vec![CLARITY, BEEPER, LISTENER]),
            (Track::Voices, Source::Voice(71), vec![LISTENER]),
            (Track::Voices, Source::Voice(72), vec![LISTENER]),
            (Track::Sounds, Source::Sounds(71), vec![LISTENER]),
        ];
        for (n, (track, source, nodes)) in sources.iter().enumerate() {
            let mut p = Pipeline::new(*track, *source, &g, false).ready();
            let mut run_here: Vec<_> = p.probes().map(|(id, ..)| id.to_string()).collect();
            run_here.sort();
            let mut nodes = nodes.clone();
            nodes.sort_unstable();
            assert_eq!(run_here, nodes);
            let level = n as f32 / 10.0;
            let out = run(&mut p, level);
            // Those of others go to the speakers, and nowhere else.
            if *track != MIC {
                assert_eq!((out.speakers[0], out.voice[0], out.sounds[0]), (level, 0.0, 0.0));
                assert!(HEARD.lock().unwrap().contains(&(*source, level)));
            }
        }
    }

    #[test]
    fn what_is_off_or_unknown_lets_through() {
        for id in ["gone", RNNOISE, MIXER] {
            let mut g = chain([slot(id)]);
            g.slot_mut(id).unwrap().on = false;
            let mut p = pipeline(&g);
            assert_eq!(p.process(&sine(), |e| panic!("{e}")).voice, sine(), "{id}");
        }
        let mut p = pipeline(&chain([slot("gone")]));
        assert_eq!(p.process(&sine(), |e| panic!("{e}")).voice, sine());
        p.configure(&chain([slot("gone"), slot(RNNOISE)]), false);
        assert_ne!(p.process(&sine(), |e| panic!("{e}")).voice, sine());
        // Without a wire to it, the end is silent.
        let none = Graph { wires: vec![], nodes: vec![slot(RNNOISE)] };
        p.configure(&none, false);
        assert!(p.process(&sine(), |e| panic!("{e}")).voice == SILENCE && !p.has_voice());
    }

    #[test]
    fn changes_do_not_interrupt_a_clip() {
        let mut p = pipeline(&chain([beeper(40.0)]));
        p.message(BEEPER, Box::new("0-2"));
        run(&mut p, 0.0);
        p.configure(&chain([slot(CLARITY), beeper(10.0), slot(RNNOISE)]), false);
        assert!((run(&mut p, 0.0).sounds[0] - 0.1).abs() < 1e-3);
        assert_eq!(run(&mut p, 0.0).sounds[0], 0.0);
    }

    #[test]
    fn speech_is_detected_only_if_somebody_asks() {
        for (graph, detect, expected) in
            [(Graph::plain(), false, false), (Graph::plain(), true, true), (chain([slot(CLARITY)]), false, true)]
        {
            let mut p = Pipeline::new(MIC, Source::Microphone, &graph, detect);
            let heard = (0..50).any(|_| p.process(&sine(), |e| panic!("{e}")).speech > 0.0);
            assert_eq!(heard, expected);
        }
    }

    #[test]
    fn it_stays_open_after_the_last_word() {
        let mut hold = Hold::default();
        assert!(!hold.open(false) && hold.open(true));
        assert_eq!((0..100).take_while(|_| hold.open(false)).count() as u32, Hold::BLOCKS - 1);
    }

    #[test]
    fn the_user_hears_every_sample_once() {
        for wired in [false, true] {
            let mut g = chain([beeper(50.0)]);
            if wired {
                connect(&mut g, "beeper:0 > speakers:0");
            }
            let mut p = pipeline(&g);
            p.message(BEEPER, Box::new("0-20"));
            let (mut queue, mut heard) = (Monitor::default(), 0.0);
            for _ in 0..40 {
                let out = run(&mut p, 0.0);
                queue.push(audible(&out.speakers).then_some(&out.speakers));
                let mut out = SILENCE;
                queue.mix(&mut out);
                heard += out.iter().sum::<f32>();
            }
            assert_eq!(heard, f32::from(wired) * 0.5 * 20.0 * CHUNK as f32);
        }
    }

    struct Broken;
    impl Node for Broken {
        fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
            block.outputs[0] = [9.0; CHUNK];
            Err("broken".into())
        }
    }

    #[test]
    fn a_failed_node_reports_once_and_is_passed_by() {
        for created in [Err("no model".into()), Ok(Box::new(Broken) as Box<dyn Node>)] {
            let (tx, rx) = mpsc::channel();
            let mut p = Pipeline::new(MIC, Source::Microphone, &chain([slot(RNNOISE)]), false);
            p.slots[0].state = State::Loading(rx);
            let mut errors = 0;
            assert_eq!(p.process(&sine(), |e| panic!("{e}")).voice, sine());
            assert_eq!(p.probes().next().unwrap().2, Health::Loading);
            tx.send(created).unwrap();
            for _ in 0..10 {
                assert_eq!(p.process(&sine(), |_| errors += 1).voice, sine());
            }
            assert_eq!(errors, 1);
            assert_eq!(p.probes().next().unwrap().2, Health::Failed);
        }
    }

    #[test]
    fn pipelines_do_not_share_nodes() {
        let mut tracks = [(); 2].map(|()| pipeline(&chain([beeper(50.0)])));
        tracks[0].message(BEEPER, Box::new("0-1"));
        assert_eq!(tracks.map(|mut p| run(&mut p, 0.0).sounds[0]), [0.5, 0.0]);
    }
}
