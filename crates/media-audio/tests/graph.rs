//! How nodes are wired up.

mod common;

use common::*;
use sleep_media_audio::graph::{Graph, MICROPHONE, VOICE, Wire};

/// Without those that go straight through.
fn wires(graph: &Graph) -> Vec<String> {
    let straight = Graph::plain().wires;
    let mut wires: Vec<_> = graph.wires.iter().filter(|w| !straight.contains(w)).map(Wire::to_string).collect();
    wires.sort();
    wires
}

#[test]
fn only_nodes_that_bring_sound_come_by_themselves() {
    install();
    let mut g = Graph::plain();
    g.complete();
    assert_eq!(wires(&g), ["beeper:0 > sounds:0", "beeper:0 > speakers:0"]);
    assert_eq!(g.nodes.len(), 1);
    // Again changes nothing, nor does it bring back what the user has taken away.
    g.disconnect(&wire("beeper:0 > speakers:0"));
    let before = g.clone();
    g.complete();
    assert_eq!(g, before);
    g.remove(BEEPER);
    g.complete();
    assert!(wires(&g).is_empty());
}

#[test]
fn nodes_are_moved_between_wires() {
    install();
    let mut g = chain(MIC, [slot("rn_noise"), slot("clarity"), slot(LISTENER), slot(BEEPER)]);
    g.put_into("clarity", &wire("in:0 > rn_noise:0"));
    assert!(wires(&g).contains(&"in:0 > clarity:0".into()) && wires(&g).contains(&"clarity:0 > rn_noise:0".into()));
    assert!(wires(&g).contains(&"rn_noise:0 > out:0".into()));
    // It hears what it is put to, and does not cut the wire.
    g.put_into(LISTENER, &wire("clarity:0 > rn_noise:0"));
    g.put_into(BEEPER, &wire("in:0 > clarity:0"));
    assert_eq!(
        wires(&g),
        [
            "beeper:0 > clarity:0",
            "clarity:0 > listener:0",
            "clarity:0 > rn_noise:0",
            "in:0 > clarity:0",
            "rn_noise:0 > out:0"
        ]
    );
    // Into its own wire, or one that is gone: nothing happens.
    let before = g.clone();
    g.put_into("clarity", &wire("in:0 > clarity:0"));
    g.put_into("clarity", &wire("in:0 > out:0"));
    assert_eq!(g, before);
    g.remove("clarity");
    assert_eq!(wires(&g).first().unwrap(), "beeper:0 > listener:0");
    assert!(wires(&g).contains(&"in:0 > rn_noise:0".into()));
}

#[test]
fn a_kind_may_be_added_twice_and_remembers_its_parameters() {
    install();
    let mut g = Graph::plain();
    assert_eq!([g.add("clarity"), g.add("clarity")], ["clarity", "clarity-2"]);
    g.put_into("clarity", &wire("in:0 > out:0"));
    g.put_into("clarity-2", &wire("people:0 > speakers:0"));
    assert_eq!(
        wires(&g),
        ["clarity-2:0 > speakers:0", "clarity:0 > out:0", "in:0 > clarity:0", "people:0 > clarity-2:0"]
    );
    assert_eq!(g.slot("clarity-2").unwrap().kind(), "clarity");
    g.slot_mut("clarity-2").unwrap().values.insert("strength".into(), 70.0);
    g.remove("clarity");
    g.remove("clarity-2");
    assert!(wires(&g).is_empty() && g.nodes.len() == 1);
    let id = g.add("clarity");
    assert!(g.slot(&id).is_some_and(|s| s.on && s.values["strength"] == 70.0));
    // One that was off in the middle of a row leaves it.
    g.put_into(&id, &wire("in:0 > out:0"));
    g.slot_mut(&id).unwrap().on = false;
    g.complete();
    assert!(!g.wires.iter().any(|w| w.touches(&id)) && g.reaches(MICROPHONE, VOICE));
}

#[test]
fn impossible_wires_are_refused() {
    install();
    let mut g = chain(MIC, [slot("rn_noise"), slot("clarity"), slot(MIXER)]);
    g.add("unavailable");
    assert!(g.connect(wire("in:0 > unavailable:8")).is_err());
    assert!(g.connect(wire("in:0 > unavailable:7")).is_ok());
    for circle in ["clarity:0 > rn_noise:0", "rn_noise:0 > rn_noise:0"] {
        assert!(g.connect(wire(circle)).unwrap_err().contains("по кругу"));
    }
    for wrong in ["in:1 > out:0", "in:0 > out:1", "in:0 > mixer:2", "in:0 > nothing:0", "sounds:0 > out:0"] {
        assert!(g.connect(wire(wrong)).is_err(), "{wrong}");
    }
    assert!(g.connect(wire("in:0 > mixer:1")).is_ok());
    // By hand, in the settings.
    g.wires.push(wire("mixer:0 > rn_noise:0"));
    g.wires.push(wire("in:0 > mixer:1"));
    g.complete();
    assert!(!g.reaches(MIXER, "rn_noise") && g.reaches(MIXER, VOICE));
}

#[test]
fn a_listener_may_hear_everybody_but_nobody_is_sent_back() {
    install();
    let mut g = chain(MIC, [slot("clarity"), slot(LISTENER)]);
    for all in ["people:0 > listener:0", "people_sounds:0 > listener:0"] {
        assert_eq!(g.connect(wire(all)), Ok(()));
    }
    let before = g.clone();
    for back in ["people:0 > out:0", "people_sounds:0 > sounds:0", "people:0 > clarity:0"] {
        assert!(g.connect(wire(back)).unwrap_err().contains("обратно"), "{back}");
    }
    assert_eq!(g, before);
}
