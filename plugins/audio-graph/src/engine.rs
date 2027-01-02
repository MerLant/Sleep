//! 10 ms worker thread that ticks all active audio pipelines.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use sleep_audio_common::{CHUNK, Samples, Source, Track, Voice, Work};
use sleep_plugin::events::Events;

use crate::extension::Registry;
use crate::graph::Graph;
use crate::pipeline::{Health, Pipeline};

const TICK: Duration = Duration::from_millis(10);
const LATE: Duration = Duration::from_millis(200);
const OWN: u64 = 0;

pub enum EngineEvent {
    NodeError(String),
    Nodes(BTreeMap<Arc<str>, Health>),
}

enum Control {
    Graph(Graph),
    Watch(Events<Work>),
    AddVoice(u64, Source, Track),
    RemoveVoice(u64),
    Stop,
}

pub struct AudioEngine {
    control: mpsc::Sender<Control>,
}

impl AudioEngine {
    pub fn start(
        graph: Graph,
        registry: Registry,
        on_event: impl FnMut(EngineEvent) + Send + 'static,
    ) -> Result<Self, std::io::Error> {
        let (control, inbox) = mpsc::channel();
        std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || Worker::new(graph, registry, Box::new(on_event)).run(&inbox))?;
        Ok(Self { control })
    }

    pub fn apply(&self, graph: Graph) {
        let _ = self.control.send(Control::Graph(graph));
    }

    pub fn watch(&self, listener: Events<Work>) {
        let _ = self.control.send(Control::Watch(listener));
    }

    pub fn add_voice(&self, id: u64, source: Source, track: Track) {
        let _ = self.control.send(Control::AddVoice(id, source, track));
    }

    pub fn remove_voice(&self, id: u64) {
        let _ = self.control.send(Control::RemoveVoice(id));
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        let _ = self.control.send(Control::Stop);
    }
}

struct Worker {
    graph: Graph,
    registry: Registry,
    watchers: Vec<Events<Work>>,
    emit: Box<dyn FnMut(EngineEvent) + Send>,
    voices: HashMap<u64, Pipeline>,
    played: Samples,
    nodes: BTreeMap<Arc<str>, Health>,
}

impl Worker {
    fn new(graph: Graph, registry: Registry, emit: Box<dyn FnMut(EngineEvent) + Send>) -> Self {
        let mut new = Self {
            graph: Graph::default(),
            registry,
            watchers: vec![],
            emit,
            voices: [(OWN, Pipeline::new(Track::Microphone, Source::Microphone))].into(),
            played: [0.0; CHUNK],
            nodes: BTreeMap::new(),
        };
        new.control(Control::Graph(graph));
        new
    }

    fn run(mut self, inbox: &mpsc::Receiver<Control>) {
        let mut due = Instant::now();
        loop {
            let now = Instant::now();
            if now >= due {
                self.tick();
                due = if now > due + LATE { now } else { due } + TICK;
                continue;
            }
            match inbox.recv_timeout(due - now) {
                Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(control) => self.control(control),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn control(&mut self, control: Control) {
        match control {
            Control::Graph(mut new) => {
                new.check_wires(&self.registry);
                self.graph = new;
                for v in self.voices.values_mut() {
                    v.configure(&self.graph, &self.registry);
                }
            }
            Control::Watch(listener) => {
                self.watchers.retain(Events::is_heard);
                self.watchers.push(listener);
            }
            Control::AddVoice(id, source, track) => {
                let mut pipeline = Pipeline::new(track, source);
                pipeline.configure(&self.graph, &self.registry);
                self.voices.insert(id, pipeline);
            }
            Control::RemoveVoice(id) => {
                self.voices.remove(&id);
            }
            Control::Stop => {}
        }
    }

    fn tick(&mut self) {
        self.watchers.retain(Events::is_heard);
        let watched = !self.watchers.is_empty();
        let mut next_played = [0.0; CHUNK];
        for pipeline in self.voices.values_mut() {
            pipeline.ran = watched.then(Vec::new);
            pipeline.process(&self.played, &mut next_played, |e| (self.emit)(EngineEvent::NodeError(e)));
        }
        self.played = next_played;
        self.tell_health();
        if watched {
            let voices = self.voices.iter_mut().filter_map(|(id, p)| {
                let nodes = p.ran.take().filter(|nodes| !nodes.is_empty())?;
                Some(Voice { id: *id, source: p.source, track: p.track, nodes })
            });
            let work: Work = voices.collect();
            self.watchers.iter().for_each(|w| w.send(work.clone()));
        }
    }

    fn tell_health(&mut self) {
        let mut nodes = BTreeMap::new();
        for (id, health) in self.voices.values().flat_map(|v| v.health()) {
            let worst = nodes.entry(id.clone()).or_insert(health);
            *worst = health.max(*worst);
        }
        if nodes != self.nodes {
            self.nodes.clone_from(&nodes);
            (self.emit)(EngineEvent::Nodes(nodes));
        }
    }
}
