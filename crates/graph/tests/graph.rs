use sleep_graph::*;

fn wire(text: &str) -> Wire {
    Wire::try_from(text.to_owned()).unwrap()
}

/// `first` has no input, `last` and `ear` have no output, `mix` has two inputs.
fn graph(wires: &[&str]) -> Graph {
    let nodes = [("first", 0, 1), ("a", 1, 1), ("b", 1, 1), ("mix", 2, 1), ("ear", 1, 0), ("last", 1, 0)];
    let node = |(id, inputs, outputs): (&str, u32, u32)| Node { id: id.into(), inputs, outputs };
    Graph { nodes: nodes.map(node).into(), wires: wires.iter().map(|w| wire(w)).collect() }
}

fn wires(graph: &Graph) -> Vec<String> {
    let mut wires: Vec<_> = graph.wires.iter().map(Wire::to_string).collect();
    wires.sort();
    wires
}

#[test]
fn only_ports_that_exist_are_connected_and_never_in_a_circle() {
    let mut g = graph(&["first:0 > a:0", "a:0 > b:0"]);
    assert_eq!(g.connect(wire("b:0 > mix:1")), Ok(()));
    for wrong in ["first:1 > a:0", "a:0 > mix:2", "a:0 > first:0", "last:0 > a:0", "gone:0 > a:0", "a:0 > gone:0"] {
        assert_eq!(g.connect(wire(wrong)), Err(Refusal::NoSuchPort), "{wrong}");
    }
    for circle in ["b:0 > a:0", "a:0 > a:0", "mix:0 > a:0"] {
        assert_eq!(g.connect(wire(circle)), Err(Refusal::Circle), "{circle}");
    }
    // Twice is once.
    assert_eq!(g.connect(wire("a:0 > b:0")), Ok(()));
    assert_eq!(g.wires.len(), 3);
    assert_eq!(after(&g.wires, ["a"]), ["a", "b", "mix"]);
    g.wires.push(wire("mix:0 > a:0"));
    g.check_wires();
    assert_eq!(g.wires.len(), 3);
}

#[test]
fn a_node_moves_and_leaves_no_gap() {
    let mut g = graph(&["first:0 > a:0", "a:0 > b:0", "b:0 > last:0"]);
    g.put_into("b", &wire("first:0 > a:0"));
    assert_eq!(wires(&g), ["a:0 > last:0", "b:0 > a:0", "first:0 > b:0"]);
    g.put_into("ear", &wire("b:0 > a:0"));
    assert_eq!(wires(&g), ["a:0 > last:0", "b:0 > a:0", "b:0 > ear:0", "first:0 > b:0"]);
    // Its own wire, one that is gone, and a node that is gone.
    let before = g.clone();
    g.put_into("b", &wire("first:0 > b:0"));
    g.put_into("mix", &wire("first:0 > last:0"));
    g.put_into("gone", &wire("first:0 > b:0"));
    assert_eq!(g, before);
    g.take_out("b");
    assert_eq!(wires(&g), ["a:0 > last:0", "first:0 > a:0", "first:0 > ear:0"]);
}

#[test]
fn a_wire_is_a_text() {
    for text in ["in:0 > rn_noise:0", "a-b_c:7 > sounds:0"] {
        assert_eq!(wire(text).to_string(), text);
    }
    for wrong in ["", "in:0", "in > out", "in:0 > out:x"] {
        assert!(Wire::try_from(wrong.to_owned()).is_err());
    }
}
