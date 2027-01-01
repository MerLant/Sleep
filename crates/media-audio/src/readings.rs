//! What the [`Meters`] say about a graph as a whole.

use std::collections::HashMap;

use crate::delay::Delay;
use crate::graph::{Graph, Track};
use crate::meter::{Meters, NodeMeter, Timing};
use crate::pipeline::Health;

/// The latest meters of all tracks.
#[derive(Debug, Default)]
pub struct Readings(HashMap<Track, Meters>);

/// How a track gets to an end.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Way {
    /// Of all nodes of the track, wherever they lead.
    pub total: Timing,
    /// The part of it that is the search for speech.
    pub detector: Timing,
    pub lag: Lag,
}

/// How late the sound gets there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Lag {
    /// In milliseconds, on the fastest and on the slowest of its ways.
    Known { shortest: f32, longest: f32 },
    /// Some node on the way has not been measured.
    Unknown,
    /// Nothing leads there.
    Nowhere,
}

impl Readings {
    pub fn insert(&mut self, meters: Meters) {
        self.0.insert(meters.track, meters);
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// A node that hears the user and the others runs for both.
    pub fn node(&self, id: &str) -> Option<NodeMeter> {
        self.0.values().flat_map(|m| &m.nodes).filter(|n| &*n.id == id).cloned().reduce(together)
    }

    /// How loud it is at a source or an end.
    pub fn level(&self, id: &str) -> f32 {
        self.0.values().filter_map(|m| m.levels.get(id)).copied().fold(0.0, f32::max)
    }

    /// `None` until something of the track has gone through the nodes.
    pub fn way(&self, graph: &Graph, track: Track, end: &str) -> Option<Way> {
        let meters = self.0.get(&track).filter(|m| m.total.peak > 0.0)?;
        // What does not run lets the sound through at once.
        let delay = |id: &str| match self.node(id) {
            Some(NodeMeter { health: Health::Running, delay: Some(delay), .. }) => match delay {
                Delay::Ms(ms) => Some(ms),
                _ => None,
            },
            _ => Some(0.0),
        };
        Some(Way { total: meters.total, detector: meters.detector, lag: lag(graph, track.source(), end, &delay) })
    }
}

fn together(a: NodeMeter, b: NodeMeter) -> NodeMeter {
    let rank = |health| [Health::Running, Health::Loading, Health::Failed].iter().position(|h| *h == health);
    NodeMeter {
        id: a.id,
        health: if rank(a.health) >= rank(b.health) { a.health } else { b.health },
        timing: Timing { mean: a.timing.mean + b.timing.mean, peak: a.timing.peak + b.timing.peak },
        input: a.input.max(b.input),
        output: a.output.max(b.output),
        delay: if matches!(a.delay, Some(Delay::Ms(_))) { a.delay } else { b.delay.or(a.delay) },
    }
}

type DelayOf<'a> = &'a dyn Fn(&str) -> Option<f32>;

fn lag(graph: &Graph, source: &str, end: &str, delay: DelayOf<'_>) -> Lag {
    match range(graph, source, end, delay) {
        Some(Some((shortest, longest))) => Lag::Known { shortest, longest },
        None if graph.reaches(source, end) => Lag::Unknown,
        _ => Lag::Nowhere,
    }
}

/// Shortest and longest delay from the source to a node. `None` if one on the way is not
/// measured, `Some(None)` if there is no way.
fn range(graph: &Graph, source: &str, node: &str, delay: DelayOf<'_>) -> Option<Option<(f32, f32)>> {
    if node == source {
        return Some(Some((0.0, 0.0)));
    }
    let mut all: Option<(f32, f32)> = None;
    for wire in graph.wires.iter().filter(|w| w.to.node == node) {
        let from = &wire.from.node;
        // Something that does not come from the source says nothing about delays.
        let Some((shortest, longest)) = range(graph, source, from, delay)? else { continue };
        let own = if from == source { 0.0 } else { delay(from)? };
        let (low, high) = all.unwrap_or((f32::INFINITY, 0.0));
        all = Some((low.min(shortest + own), high.max(longest + own)));
    }
    Some(all)
}
