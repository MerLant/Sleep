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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::graph::{MICROPHONE, VOICE, Wire};

    fn graph(wires: &[&str]) -> Graph {
        let wires = wires.iter().map(|w| Wire::try_from((*w).to_owned()).unwrap()).collect();
        Graph { wires, nodes: vec![] }
    }

    #[test]
    fn delays_add_up_along_every_way() {
        let delay = |id: &str| match id {
            "a" => Some(10.0),
            "b" => Some(36.0),
            "new" => None,
            _ => Some(0.0),
        };
        let of = |wires: &[&str]| lag(&graph(wires), MICROPHONE, VOICE, &delay);
        let known = |shortest, longest| Lag::Known { shortest, longest };
        assert_eq!(of(&["in:0 > a:0", "a:0 > b:0", "b:0 > out:0"]), known(46.0, 46.0));
        assert_eq!(of(&["in:0 > a:0", "a:0 > mix:0", "in:0 > mix:1", "mix:0 > out:0"]), known(0.0, 10.0));
        // Sounds beside the voice do not count, nor do those added to it.
        assert_eq!(of(&["in:0 > out:0", "in:0 > b:0", "b:0 > sounds:0", "pad:0 > out:0"]), known(0.0, 0.0));
        assert_eq!(of(&["in:0 > new:0", "new:0 > out:0"]), Lag::Unknown);
        assert_eq!(of(&["pad:0 > out:0"]), Lag::Nowhere);
    }

    #[test]
    fn a_node_that_runs_for_all_is_added_up() {
        let meters = |track, health, ms: f32, delay| Meters {
            track,
            nodes: vec![NodeMeter {
                id: Arc::from("a"),
                health,
                timing: Timing { mean: ms, peak: ms },
                input: ms / 10.0,
                output: 0.0,
                delay: Some(delay),
            }],
            detector: Timing::default(),
            total: Timing { mean: ms, peak: ms },
            levels: HashMap::from([(MICROPHONE, ms / 10.0)]),
        };
        let mut all = Readings::default();
        let g = graph(&["in:0 > a:0", "a:0 > out:0"]);
        assert!(all.node("a").is_none() && all.way(&g, Track::Microphone, VOICE).is_none());
        all.insert(meters(Track::Microphone, Health::Running, 1.0, Delay::Measuring));
        assert_eq!(all.way(&g, Track::Microphone, VOICE).unwrap().lag, Lag::Unknown);
        all.insert(meters(Track::Voices, Health::Running, 2.0, Delay::Ms(10.0)));
        let both = all.node("a").unwrap();
        assert_eq!((both.timing.mean, both.input, both.delay), (3.0, 0.2, Some(Delay::Ms(10.0))));
        assert_eq!(all.level(MICROPHONE), 0.2);
        let way = all.way(&g, Track::Microphone, VOICE).unwrap();
        assert_eq!((way.total.mean, way.lag), (1.0, Lag::Known { shortest: 10.0, longest: 10.0 }));
        // One that has failed is passed by.
        all.insert(meters(Track::Voices, Health::Failed, 2.0, Delay::Ms(10.0)));
        assert_eq!(all.node("a").unwrap().health, Health::Failed);
        assert_eq!(all.way(&g, Track::Microphone, VOICE).unwrap().lag, Lag::Known { shortest: 0.0, longest: 0.0 });
    }
}
