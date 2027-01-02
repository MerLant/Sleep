//! Measurements across tracks and along paths through the graph.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::Track;
use crate::delay::Delay;
use crate::meter::{NodeMeter, Timing};
use sleep_plugin::state::Wire;

type Graph = [Wire];

/// The latest meters of all tracks.
#[derive(Debug, Default)]
pub struct Readings {
    pub totals: HashMap<Track, Timing>,
    pub nodes: BTreeMap<Arc<str>, NodeMeter>,
}

/// How a track gets to an end.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Way {
    /// Of all nodes of the track, wherever they lead.
    pub total: Timing,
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
    /// Nodes shared by several tracks appear on a single card.
    pub fn add(&mut self, id: Arc<str>, node: NodeMeter) {
        let combined = self.nodes.entry(id).or_default();
        combined.role = node.role;
        combined.timing.mean += node.timing.mean;
        combined.timing.peak += node.timing.peak;
        combined.input = combined.input.max(node.input);
        combined.output = combined.output.max(node.output);
        if !matches!(combined.delay, Some(Delay::Ms(_))) {
            combined.delay = node.delay.or(combined.delay);
        }
    }

    /// `None` until something of the track has gone through the nodes.
    pub fn way(&self, graph: &Graph, track: Track, source: &str, end: &str) -> Option<Way> {
        let &total = self.totals.get(&track).filter(|t| t.peak > 0.0)?;
        Some(Way { total, lag: self.lag(graph, source, end) })
    }

    fn lag(&self, graph: &Graph, source: &str, node: &str) -> Lag {
        if node == source {
            return Lag::Known { shortest: 0.0, longest: 0.0 };
        }
        let (mut low, mut high) = (f32::INFINITY, 0.0_f32);
        for wire in graph.iter().filter(|w| w.to.node == node) {
            let from = &wire.from.node;
            let (shortest, longest) = match self.lag(graph, source, from) {
                Lag::Nowhere => continue,
                Lag::Unknown => return Lag::Unknown,
                Lag::Known { shortest, longest } => (shortest, longest),
            };
            let own = match self.nodes.get(from.as_str()).and_then(|n| n.delay) {
                _ if from == source => 0.0,
                None => 0.0,
                Some(Delay::Ms(ms)) => ms,
                Some(_) => return Lag::Unknown,
            };
            low = low.min(shortest + own);
            high = high.max(longest + own);
        }
        if low.is_infinite() { Lag::Nowhere } else { Lag::Known { shortest: low, longest: high } }
    }
}
