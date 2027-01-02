use sleep_plugin::state::Wire;
use sleep_plugin_meter::{
    Track,
    delay::Delay,
    meter::{NodeMeter, Timing},
    readings::*,
};

use sleep_plugin::state::Port;

const MIC: Track = Track::Microphone;
const ROOM: &str = "out";
fn graph(wires: &[&str]) -> Vec<Wire> {
    let port = |s: &str| Port { node: s.split_once(':').unwrap().0.to_string(), number: 0 };
    wires
        .iter()
        .map(|s| {
            let (a, b) = s.split_once(" > ").unwrap();
            Wire { from: port(a), to: port(b) }
        })
        .collect()
}
fn timing(ms: f32) -> Timing {
    Timing { mean: ms, peak: ms }
}
fn node(ms: f32, delay: Delay) -> NodeMeter {
    NodeMeter { timing: timing(ms), input: ms / 10.0, output: 0.0, delay: Some(delay), ..Default::default() }
}

#[test]
fn delays_add_up_along_every_way() {
    let nodes = [("a", Delay::Ms(10.0)), ("b", Delay::Ms(36.0)), ("new", Delay::Measuring)];
    let mut all = Readings::default();
    all.totals.insert(MIC, timing(1.0));
    for (id, delay) in nodes {
        all.add(id.into(), node(1.0, delay));
    }
    let lag = |wires: &[&str]| all.way(&graph(wires), MIC, "in", ROOM).unwrap().lag;
    let known = |shortest, longest| Lag::Known { shortest, longest };
    assert_eq!(lag(&["in:0 > a:0", "a:0 > b:0", "b:0 > out:0"]), known(46.0, 46.0));
    assert_eq!(lag(&["in:0 > a:0", "a:0 > mix:0", "in:0 > mix:1", "mix:0 > out:0"]), known(0.0, 10.0));
    // What goes elsewhere does not count, nor does what is added.
    assert_eq!(lag(&["in:0 > out:0", "in:0 > b:0", "b:0 > speakers:0", "pad:0 > out:0"]), known(0.0, 0.0));
    assert_eq!(lag(&["in:0 > new:0", "new:0 > out:0"]), Lag::Unknown);
    assert_eq!(lag(&["pad:0 > out:0"]), Lag::Nowhere);
}

#[test]
fn a_node_that_runs_for_all_is_added_up() {
    let mut all = Readings::default();
    let g = graph(&["in:0 > a:0", "a:0 > out:0"]);
    assert!(all.nodes.is_empty() && all.way(&g, MIC, "in", ROOM).is_none());
    all.totals.insert(MIC, timing(1.0));
    all.add("a".into(), node(1.0, Delay::Measuring));
    assert_eq!(all.way(&g, MIC, "in", ROOM).unwrap().lag, Lag::Unknown);
    all.totals.insert(Track::People, timing(2.0));
    all.add("a".into(), node(2.0, Delay::Ms(10.0)));
    let both = &all.nodes["a"];
    assert_eq!((both.timing.mean, both.input, both.delay), (3.0, 0.2, Some(Delay::Ms(10.0))));
    let way = all.way(&g, MIC, "in", ROOM).unwrap();
    assert_eq!((way.total.mean, way.lag), (1.0, Lag::Known { shortest: 10.0, longest: 10.0 }));
}
