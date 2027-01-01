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

#[derive(Debug, Default)]
pub struct NodeMeter {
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
    clock: Clock,
    trace: Option<Trace>,
    delay: Option<Delay>,
    now: Option<Duration>,
    input: f32,
    output: f32,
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
        let active = voices.iter().filter(|v| Track::of(v) == track);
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
                *gauge.now.get_or_insert_default() += ran.took;
                total += ran.took;
                gauge.input = gauge.input.max(peak(&ran.inputs));
                gauge.output = gauge.output.max(peak(&ran.outputs));
                if Some(voice.id) == self.example
                    && let (Some(input), Some(output)) = (ran.inputs.first(), ran.outputs.first())
                {
                    let trace = gauge.trace.get_or_insert_default();
                    gauge.delay = Some(trace.push(&[loudness(input), loudness(output)]));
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
            readings.add(
                id.clone(),
                NodeMeter {
                    timing: g.clock.report(),
                    input: std::mem::take(&mut g.input),
                    output: std::mem::take(&mut g.output),
                    delay: g.delay,
                },
            );
        }
    }
}
