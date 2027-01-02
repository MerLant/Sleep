use sleep_client::settings::Settings;
use sleep_media_audio::graph::Wire;

fn parse(text: &str) -> Settings {
    let mut s: Settings = toml::from_str(text).unwrap();
    s.sound.complete();
    s
}

/// The kinds of the nodes on the way from one to the other.
fn row<'a>(s: &'a Settings, from: &str, to: &str) -> Vec<&'a str> {
    let next = |at: &str| s.sound.wires.iter().find(|w| w.from.node == at).map(|w| w.to.node.as_str());
    let nodes = std::iter::successors(next(from), |at| next(at)).take_while(|at| *at != to);
    nodes.map(|id| s.sound.slot(id).unwrap().kind()).collect()
}

#[test]
fn no_nodes_before_plugins_offer_them() {
    let s = parse("");
    assert!(s.sound.nodes.is_empty() && s.sound.wires.is_empty());
}

#[test]
fn a_plugin_that_is_not_allowed_does_not_run() {
    let s = parse("[sound]\nwires = [\"in:0 > pad:0\", \"pad:0 > out:0\"]\n[[sound.nodes]]\nid = \"pad\"\non = true");
    assert!(s.sound.slot("pad").unwrap().on);
    assert!(!s.running().slot("pad").unwrap().on);
    assert_eq!(row(&s, "in", "out"), ["pad"]);
}

#[test]
fn wires_and_values_survive_saving() {
    let mut s = parse("plugins = [\"gigaedge\"]");
    s.sound.wires = vec![Wire::between("in", "out"), Wire::between("people", "speakers")];
    s.sound.complete();
    let another = s.sound.add("clarity");
    let first = s.sound.wires.iter().find(|w| w.from.node == "in").unwrap().clone();
    s.sound.put_into(&another, &first);

    s.sound.nodes[0].values.insert("volume".into(), 70.0);
    s.sound.disconnect(&Wire::between("people", "speakers"));
    s.sound.add("out");
    assert_eq!(parse(&toml::to_string_pretty(&s).unwrap()), s);
}
