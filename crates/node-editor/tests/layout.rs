use sleep_node_editor::layout::*;
use sleep_node_editor::{Node, Wire};

const PINNED: [(&str, bool, usize); 5] =
    [("in", true, 0), ("people", true, 2), ("out", false, 0), ("sounds", false, 1), ("speakers", false, 2)];

/// The nodes with their pins, and the wires.
type Drawn = (Vec<Node>, Vec<Option<usize>>, Vec<Wire>);

/// From wires like `a:0 > b:1`, and nodes without any.
fn graph(wires: &[&str], loose: &[&str]) -> Drawn {
    let wires: Vec<Wire> = wires.iter().map(|w| Wire::try_from((*w).to_owned()).unwrap()).collect();
    let node = |id: &str, inputs: usize| {
        let names = |count| vec!["port".into(); count];
        Node { id: id.to_owned().into(), inputs: names(inputs), outputs: names(1) }
    };
    let mut nodes: Vec<Node> = PINNED.iter().map(|(id, first, _)| node(id, if *first { 0 } else { 1 })).collect();
    let mut pins: Vec<Option<usize>> = PINNED.iter().map(|(.., lane)| Some(*lane)).collect();
    let used = wires.iter().flat_map(|w| [w.from.node.as_str(), w.to.node.as_str()]);
    for id in used.chain(loose.iter().copied()) {
        if nodes.iter().all(|n| n.id != id) {
            nodes.push(node(id, 2));
            pins.push(None);
        }
    }
    (nodes, pins, wires)
}

#[test]
fn a_row_stays_a_row_and_a_source_stands_beside_its_end() {
    let wires = ["in:0 > a:0", "a:0 > b:0", "b:0 > out:0", "pad:0 > sounds:0", "a:0 > ear:0"];
    let (nodes, pins, wires) = graph(&wires, &["idle"]);
    let layout = Layout::new(&nodes, &pins, &wires);
    let cell = |id: &str| layout.cells[nodes.iter().position(|n| n.id == id).unwrap()];
    assert_eq!(["in", "a", "b", "out"].map(cell), [(0, 0), (1, 0), (2, 0), (3, 0)]);
    assert_eq!((cell("pad"), cell("ear").0), ((2, 1), 2));
    // Pinned cards keep their lanes, and a node without wires waits at the very bottom.
    assert_eq!(["people", "speakers"].map(cell), [(0, 2), (3, 2)]);
    let others = nodes.iter().zip(&layout.cells).filter(|(n, _)| n.id != "idle");
    assert!(others.map(|(_, (_, lane))| *lane).max() < Some(cell("idle").1));
    let (width, height) = layout.extent();
    for (x, y) in layout.cells.iter().map(|c| corner(*c)) {
        assert!(x + CARD.0 < width && y + CARD.1 < height);
    }
}

#[test]
fn no_two_cards_or_passing_wires_share_a_place() {
    let wires = ["in:0 > a:0", "a:0 > b:0", "b:0 > mix:0", "in:0 > mix:1", "mix:0 > out:0", "in:0 > out:0"];
    let (nodes, pins, wires) = graph(&wires, &[]);
    let layout = Layout::new(&nodes, &pins, &wires);
    let mut all: Vec<(i32, i32)> = layout.cells.iter().map(|c| corner(*c)).map(|(x, y)| (x as i32, y as i32)).collect();
    // Passing wires have two points for every cell, the first at its left edge.
    for (_, points) in &layout.ways {
        let passed = points[1..points.len() - 1].iter().step_by(2);
        all.extend(passed.map(|(x, y)| (*x as i32, (y - CARD.1 / 2.0) as i32)));
    }
    let number = all.len();
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), number);
    let cells = |n: usize| layout.ways[n].1.len() / 2 - 1;
    assert_eq!((cells(0), cells(3), cells(5)), (0, 2, 3));
    // Every wire begins at its card, ends at the other one and never turns back.
    for (wire, points) in &layout.ways {
        assert_eq!(points.first().copied(), layout.port(&nodes, &wire.from, true));
        assert_eq!(points.last().copied(), layout.port(&nodes, &wire.to, false));
        assert!(points.windows(2).all(|p| p[0].0 < p[1].0));
    }
}

#[test]
fn little_or_nonsense_is_no_problem() {
    let (nodes, pins, _) = graph(&[], &[]);
    assert_eq!(Layout::new(&nodes, &pins, &[]).cells, [(0, 0), (0, 2), (1, 0), (1, 1), (1, 2)]);
    assert!(Layout::new(&[], &[], &[]).cells.is_empty());
    // Wires of nodes that are not there, and a circle.
    let (.., gone) = graph(&["in:0 > gone:0"], &[]);
    assert!(Layout::new(&nodes, &pins, &gone).ways.is_empty());
    let (nodes, pins, circle) = graph(&["a:0 > b:0", "b:0 > a:0"], &[]);
    assert_eq!(Layout::new(&nodes, &pins, &circle).ways.len(), 2);
}
