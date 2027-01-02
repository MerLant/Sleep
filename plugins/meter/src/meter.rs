//! What the user sees of the nodes at work.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use crate::delay::{Delay, Trace, loudness};
use crate::{Track, readings::Readings};
use sleep_plugin::sound::{Samples, Voice};

/// How long nodes take for 10 ms of sound, over the last seconds. In milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Timing {
    pub mean: f32,
    pub peak: f32,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NodeMeter {
    pub role: sleep_plugin::sound::Role,
    pub timing: Timing,
    /// The loudest sample lately, nominally up to 1.
    pub input: f32,
    pub output: f32,
    /// `None` without an input or an output.
    pub delay: Option<Delay>,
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
    reading: NodeMeter,
    clock: Clock,
    trace: Option<Trace>,
    now: Option<Duration>,
}

#[derive(Default)]
pub struct Meter {
    gauges: HashMap<Arc<str>, Gauge>,
    total: Clock,
    example: Option<u64>,
}

fn peak(ports: &[Samples]) -> f32 {
    ports.as_flattened().iter().fold(0.0_f32, |p, s| p.max(s.abs()))
}

impl Meter {
    pub fn tick(&mut self, track: Track, voices: &[Voice]) {
        let active = voices.iter().filter(|v| v.track == track);
        if !active.clone().any(|v| Some(v.id) == self.example) {
            self.example = active.clone().next().map(|v| v.id);
            for gauge in self.gauges.values_mut() {
                gauge.trace = None;
            }
        }
        // Keep the last timings during silence.
        if self.example.is_none() {
            return;
        }
        let mut total = Duration::ZERO;
        for voice in active {
            for ran in &voice.nodes {
                let gauge = self.gauges.entry(ran.node.clone()).or_default();
                let reading = &mut gauge.reading;
                reading.role = ran.role;
                *gauge.now.get_or_insert_default() += ran.took;
                total += ran.took;
                reading.input = reading.input.max(peak(&ran.inputs));
                reading.output = reading.output.max(peak(&ran.outputs));
                if Some(voice.id) == self.example
                    && let (Some(input), Some(output)) = (ran.inputs.first(), ran.outputs.first())
                {
                    let trace = gauge.trace.get_or_insert_default();
                    reading.delay = Some(trace.push(&[loudness(input), loudness(output)]));
                }
            }
        }
        self.gauges.retain(|_, g| {
            let Some(took) = g.now.take() else { return false };
            g.clock.add(took);
            true
        });
        self.total.add(total);
    }

    pub fn report(&mut self, track: Track, readings: &mut Readings) {
        readings.totals.insert(track, self.total.report());
        for (id, g) in &mut self.gauges {
            g.reading.timing = g.clock.report();
            readings.add(id.clone(), g.reading);
            g.reading.input = 0.0;
            g.reading.output = 0.0;
        }
    }
}
