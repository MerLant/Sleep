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
    /// [`Track::Microphone`], or [`Track::Voices`] for all that comes from others.
    pub track: Track,
    pub nodes: Vec<NodeMeter>,
    /// The search for speech, which is no node.
    pub detector: Timing,
    pub total: Timing,
    /// How loud it is at the sources and at the ends.
    pub levels: HashMap<&'static str, f32>,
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
    track: Track,
    ticks: u32,
    gauges: HashMap<Arc<str>, Gauge>,
    order: Vec<(Arc<str>, bool)>,
    detector: Clock,
    total: Clock,
    levels: HashMap<&'static str, f32>,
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
            levels: HashMap::new(),
        }
    }

    /// How loud it was at a source or an end.
    pub fn level(&mut self, at: &'static str, peak: f32) {
        let level = self.levels.entry(at).or_default();
        *level = level.max(peak);
    }

    /// Call every 10 ms, with all pipelines of the track.
    pub fn tick<'a>(
        &mut self,
        pipelines: impl Iterator<Item = &'a mut Pipeline>,
        delays: &mut Delays,
    ) -> Option<Meters> {
        let mut detected = None::<Duration>;
        for (n, pipeline) in pipelines.enumerate() {
            if n == 0 {
                self.order.clear();
            }
            let (ran, took) = (pipeline.take_ran(), pipeline.detected());
            let mut empty = true;
            for (id, extension, health, probe) in pipeline.probes() {
                empty = false;
                let gauge = self.gauges.entry(id.clone()).or_default();
                gauge.health = Some(health);
                if ran {
                    *gauge.now.get_or_insert_default() += probe.took;
                    gauge.input = gauge.input.max(probe.input);
                    gauge.output = gauge.output.max(probe.output);
                }
                if self.order.iter().all(|(known, _)| known != id) {
                    self.order.push((id.clone(), !extension.inputs.is_empty() && !extension.outputs.is_empty()));
                }
            }
            // What goes straight through takes no time, and would only spoil the mean.
            if ran && !(empty && took.is_zero()) {
                *detected.get_or_insert_default() += took;
            }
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
        (self.ticks >= Self::TICKS).then(|| self.report(delays))
    }

    fn report(&mut self, delays: &mut Delays) -> Meters {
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
                delay: delayed.then(|| delays.get(&(self.track, id.clone()))),
            });
        }
        Meters {
            track: self.track,
            nodes,
            detector: self.detector.report(),
            total: self.total.report(),
            levels: std::mem::take(&mut self.levels),
        }
    }
}

#[cfg(test)]
mod tests {
    use sleep_plugin::sound::Source;

    use super::*;
    use crate::CHUNK;
    use crate::graph::{Graph, SPEAKERS};
    use crate::testing::{LISTENER, slot};

    #[test]
    fn voices_are_added_up_and_silence_keeps_the_times() {
        let graph = Graph::chain(Track::Voices, [slot("rn_noise"), slot("clarity"), slot(LISTENER)]);
        let mut voices = [(); 2].map(|()| Pipeline::new(Track::Voices, Source::Voice(1), &graph, false).ready());
        voices.iter_mut().for_each(|v| v.probing = true);
        let (mut meter, mut delays) = (Meter::new(Track::Voices), Delays::start());
        let mut report = |talking: usize, voices: &mut [Pipeline]| {
            let mut last = None;
            for _ in 0..Meter::TICKS {
                for v in &mut voices[..talking] {
                    v.process(&[0.5; CHUNK], |e| panic!("{e}"));
                }
                meter.level(SPEAKERS, 0.25);
                last = meter.tick(voices.iter_mut(), &mut delays);
            }
            last.unwrap()
        };
        let both = report(2, &mut voices);
        assert_eq!(both.nodes.iter().map(|n| &*n.id).collect::<Vec<_>>(), ["rn_noise", "clarity", LISTENER]);
        let noise = &both.nodes[0];
        assert!(noise.timing.mean > 0.0 && noise.timing.peak >= noise.timing.mean);
        assert_eq!((noise.input, noise.health, noise.delay), (0.5, Health::Running, Some(Delay::Measuring)));
        assert_eq!((both.nodes[2].output, both.nodes[2].delay), (0.0, None));
        let sum = both.detector.mean + both.nodes.iter().map(|n| n.timing.mean).sum::<f32>();
        assert!((both.total.mean - sum).abs() < 1e-3);
        assert_eq!(both.levels[SPEAKERS], 0.25);
        let silent = report(0, &mut voices);
        assert_eq!(silent.nodes[0].timing, noise.timing);
        assert_eq!(silent.nodes[0].input, 0.0);
    }
}
