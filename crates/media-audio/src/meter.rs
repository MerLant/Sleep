//! What the user sees of the nodes at work.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use crate::delay::{Delay, Delays};
use crate::graph::Track;
use crate::pipeline::{Health, Pipeline};

/// How long nodes take for 10 ms of sound, over the last seconds. In milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Timing {
    pub mean: f32,
    pub peak: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodeMeter {
    pub id: Arc<str>,
    pub health: Health,
    pub timing: Timing,
    /// The loudest sample lately, nominally up to 1.
    pub input: f32,
    pub output: f32,
    /// `None` without an input or an output.
    pub delay: Option<Delay>,
}

/// All nodes that run for the user, or those that run for the others, added up.
#[derive(Debug, Clone, PartialEq)]
pub struct Meters {
    pub track: Track,
    pub nodes: Vec<NodeMeter>,
    /// The search for speech, which is no node.
    pub detector: Timing,
    pub total: Timing,
}

#[derive(Default)]
struct Clock {
    /// Sum, longest and number, for every report.
    parts: VecDeque<(Duration, Duration, u32)>,
    now: (Duration, Duration, u32),
}

impl Clock {
    /// 3 s.
    const PARTS: usize = 30;

    fn add(&mut self, took: Duration) {
        self.now = (self.now.0 + took, self.now.1.max(took), self.now.2 + 1);
    }

    fn report(&mut self) -> Timing {
        if self.now.2 > 0 {
            self.parts.push_back(std::mem::take(&mut self.now));
            self.parts.drain(..self.parts.len().saturating_sub(Self::PARTS));
        }
        let ms = |time: Duration| time.as_secs_f32() * 1000.0;
        let number: u32 = self.parts.iter().map(|p| p.2).sum();
        let sum: Duration = self.parts.iter().map(|p| p.0).sum();
        Timing {
            mean: ms(sum) / number.max(1) as f32,
            peak: ms(self.parts.iter().map(|p| p.1).max().unwrap_or_default()),
        }
    }
}

#[derive(Default)]
struct Gauge {
    clock: Clock,
    now: Option<Duration>,
    health: Option<Health>,
    input: f32,
    output: f32,
}

/// Collects over 100 ms.
pub struct Meter {
    pub track: Track,
    ticks: u32,
    gauges: HashMap<Arc<str>, Gauge>,
    order: Vec<(Arc<str>, bool)>,
    detector: Clock,
    total: Clock,
    delays: Delays,
    /// Whose voice tells the delays. One is enough, as the nodes are the same for all.
    example: Option<u64>,
}

impl Meter {
    const TICKS: u32 = 10;

    pub fn new(track: Track) -> Self {
        Self {
            track,
            ticks: 0,
            gauges: HashMap::new(),
            order: vec![],
            detector: Clock::default(),
            total: Clock::default(),
            delays: Delays::start(),
            example: None,
        }
    }

    /// This node has changed.
    pub fn forget(&mut self, id: &str) {
        self.delays.forget((self.track, id.into()));
    }

    /// Call every 10 ms, with all pipelines of the track by the ids of their voices.
    pub fn tick<'a>(&mut self, pipelines: impl Iterator<Item = (u64, &'a mut Pipeline)>) -> Option<Meters> {
        let mut detected = None::<Duration>;
        let mut talking = vec![];
        for (n, (voice, pipeline)) in pipelines.enumerate() {
            if n == 0 {
                self.order.clear();
            }
            let (ran, took) = (pipeline.take_ran(), pipeline.detected());
            for (id, extension, health, probe) in pipeline.probes() {
                let changes = !extension.inputs.is_empty() && !extension.outputs.is_empty();
                let gauge = self.gauges.entry(id.clone()).or_default();
                gauge.health = Some(health);
                if ran {
                    *gauge.now.get_or_insert_default() += probe.took;
                    gauge.input = gauge.input.max(probe.input);
                    gauge.output = gauge.output.max(probe.output);
                    if changes && health == Health::Running && self.example == Some(voice) {
                        self.delays.heard((self.track, id.clone()), probe.heard, pipeline.speech);
                    }
                }
                if self.order.iter().all(|(known, _)| known != id) {
                    self.order.push((id.clone(), changes));
                }
            }
            if ran {
                *detected.get_or_insert_default() += took;
                talking.push(voice);
            }
        }
        if !self.example.is_some_and(|e| talking.contains(&e)) {
            self.example = talking.first().copied();
            self.delays.interrupted(self.track);
        }
        let order = &self.order;
        self.gauges.retain(|id, _| order.iter().any(|(o, _)| o == id));
        // While nobody speaks, the last times stay.
        if let Some(detected) = detected {
            let mut total = detected;
            self.detector.add(detected);
            for gauge in self.gauges.values_mut() {
                if let Some(took) = gauge.now.take() {
                    total += took;
                    gauge.clock.add(took);
                }
            }
            self.total.add(total);
        }
        self.ticks += 1;
        (self.ticks >= Self::TICKS).then(|| self.report())
    }

    fn report(&mut self) -> Meters {
        self.ticks = 0;
        let mut nodes = vec![];
        for (id, delayed) in &self.order {
            let Some(gauge) = self.gauges.get_mut(id) else { continue };
            nodes.push(NodeMeter {
                id: id.clone(),
                health: gauge.health.unwrap_or(Health::Running),
                timing: gauge.clock.report(),
                input: std::mem::take(&mut gauge.input),
                output: std::mem::take(&mut gauge.output),
                delay: delayed.then(|| self.delays.get(&(self.track, id.clone()))),
            });
        }
        Meters { track: self.track, nodes, detector: self.detector.report(), total: self.total.report() }
    }
}
