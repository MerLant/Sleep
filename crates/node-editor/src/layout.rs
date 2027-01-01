//! Where everything is. It follows from the wires, so there is nothing to tidy up.

use std::collections::HashMap;

use crate::{Node, Port, Wire};

pub const CARD: (f32, f32) = (160.0, 104.0);
/// Between cards, where the wires are, and the names of the ports.
pub const GAP: (f32, f32) = (80.0, 18.0);
const EDGE: f32 = 12.0;
/// Of a node that hears nothing. The first lane is for what is already on its way.
const ASIDE: usize = 1;

/// A column and a lane.
pub type Cell = (usize, usize);

/// Columns and lanes of the cards.
#[derive(Debug, Default, PartialEq)]
pub struct Layout {
    /// In the order of the nodes.
    pub cells: Vec<Cell>,
    /// The points every wire goes through: from a card to the gap behind it, and so on.
    pub ways: Vec<(Wire, Vec<(f32, f32)>)>,
    size: Cell,
}

impl Layout {
    /// The wires must not go in a circle. Those of unknown nodes are left out.
    /// `pins` has the lanes of the nodes that are pinned, see [`Card`](crate::Card).
    pub fn new(nodes: &[Node], pins: &[Option<usize>], wires: &[Wire]) -> Self {
        let number: HashMap<&str, usize> = nodes.iter().enumerate().map(|(i, n)| (n.id.as_ref(), i)).collect();
        // By the numbers of the nodes from here on.
        let known: Vec<(usize, usize, &Wire)> = wires
            .iter()
            .filter_map(|l| Some((*number.get(l.from.node.as_str())?, *number.get(l.to.node.as_str())?, l)))
            .collect();
        let wired = |n: usize| known.iter().any(|(from, to, _)| *from == n || *to == n);
        let (pinned, free): (Vec<usize>, Vec<usize>) = (0..nodes.len()).partition(|n| pins[*n].is_some());
        let (starts, ends): (Vec<usize>, Vec<usize>) = pinned.into_iter().partition(|n| nodes[*n].inputs.is_empty());
        let (inner, loose): (Vec<usize>, Vec<usize>) = free.into_iter().partition(|n| wired(*n));
        let placed: Vec<usize> = starts.iter().chain(&inner).chain(&ends).copied().collect();

        // Every node comes after all that it hears. Without circles that is settled after
        // as many rounds as there are nodes.
        let mut column: Vec<usize> = (0..nodes.len()).map(|n| usize::from(!starts.contains(&n))).collect();
        for _ in &placed {
            for (from, to, _) in &known {
                column[*to] = column[*to].max(column[*from] + 1);
            }
        }
        let last = placed.iter().filter(|n| !ends.contains(n)).map(|n| column[*n] + 1).max().unwrap_or(1);
        ends.iter().for_each(|end| column[*end] = last);
        // One that hears nothing stands right before the first that hears it.
        for node in inner.iter().filter(|n| known.iter().all(|(_, to, _)| to != *n)) {
            let next = known.iter().filter(|(from, ..)| from == node).map(|(_, to, _)| column[*to]).min();
            if let Some(next) = next {
                column[*node] = next.saturating_sub(1).max(1);
            }
        }

        let mut lanes: Vec<Option<usize>> = vec![None; nodes.len()];
        // The cells a wire goes through between its two cards.
        let mut passed: Vec<Vec<Cell>> = vec![vec![]; known.len()];
        let mut height = 1;
        for c in 0..=last {
            let mut taken: Vec<usize> = vec![];
            let mut take = |wanted: usize| {
                let lane = (wanted..).find(|l| !taken.contains(l)).unwrap_or(wanted);
                taken.push(lane);
                height = height.max(lane + 1);
                lane
            };
            // Those with a lane of their own, then those that hear nothing. The others keep
            // the lane of what they hear.
            let heard = |node: usize, lanes: &[Option<usize>]| {
                known.iter().filter(|(_, to, _)| *to == node).filter_map(|(from, ..)| lanes[*from]).min()
            };
            let mut here: Vec<usize> = placed.iter().copied().filter(|n| column[*n] == c).collect();
            here.sort_by_key(|n| (pins[*n].is_none(), heard(*n, &lanes)));
            for node in here {
                let wanted = pins[node].or_else(|| heard(node, &lanes)).unwrap_or(ASIDE);
                lanes[node] = Some(take(wanted));
            }
            // Wires that go further must not hide behind the cards.
            for ((from, to, _), way) in known.iter().zip(&mut passed) {
                if column[*from] < c && c < column[*to] {
                    let before = way.last().map(|(_, lane)| *lane).or(lanes[*from]);
                    way.push((c, take(before.unwrap_or(ASIDE))));
                }
            }
        }

        let width = last + 1;
        let mut cells: Vec<Cell> = column.into_iter().zip(lanes).map(|(c, lane)| (c, lane.unwrap_or(0))).collect();
        // Those without wires wait below.
        for (i, node) in loose.iter().enumerate() {
            cells[*node] = (i % width, height + i / width);
        }
        let ways = known.iter().zip(passed).map(|((from, to, wire), passed)| {
            let mut points = vec![port(cells[*from], wire.from.number, nodes[*from].outputs.len(), true)];
            for cell in passed {
                let (x, y) = corner(cell);
                points.extend([(x, y + CARD.1 / 2.0), (x + CARD.0, y + CARD.1 / 2.0)]);
            }
            points.push(port(cells[*to], wire.to.number, nodes[*to].inputs.len(), false));
            ((*wire).clone(), points)
        });
        Self { ways: ways.collect(), size: (width, height + loose.len().div_ceil(width)), cells }
    }

    pub fn extent(&self) -> (f32, f32) {
        let (x, y) = corner(self.size);
        (x - GAP.0 + EDGE, y - GAP.1 + EDGE)
    }

    pub fn port(&self, nodes: &[Node], at: &Port, output: bool) -> Option<(f32, f32)> {
        let number = nodes.iter().position(|n| n.id == at.node.as_str())?;
        let ports = if output { &nodes[number].outputs } else { &nodes[number].inputs };
        Some(port(self.cells[number], at.number, ports.len(), output))
    }
}

pub fn corner((column, lane): Cell) -> (f32, f32) {
    (EDGE + column as f32 * (CARD.0 + GAP.0), EDGE + lane as f32 * (CARD.1 + GAP.1))
}

fn port(cell: Cell, number: u32, count: usize, output: bool) -> (f32, f32) {
    let (x, y) = corner(cell);
    (if output { x + CARD.0 } else { x }, y + port_height(number, count))
}

pub fn port_height(number: u32, count: usize) -> f32 {
    CARD.1 * (number + 1) as f32 / (count.max(1) + 1) as f32
}

/// In the last gap: wires of one output part before that.
pub fn middle(points: &[(f32, f32)]) -> (f32, f32) {
    let [.., a, b] = points else { return (0.0, 0.0) };
    (f32::midpoint(a.0, b.0), f32::midpoint(a.1, b.1))
}
