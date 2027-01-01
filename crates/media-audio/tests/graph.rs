//! How nodes are wired up.

mod common;

use common::*;
use sleep_media_audio::graph::{
    Graph, MAX_EXITS, MICROPHONE, ON_REQUEST, ONLY_SPEECH, PEOPLE, ROOM, SPEAKERS, STREAMS, Wire,
};
use sleep_plugin::sound::{Kind, MONO, Ports, STEREO};

/// Without those that go straight through.
fn wires(graph: &Graph) -> Vec<String> {
    let straight = Graph::plain().wires;
    let mut wires: Vec<_> = graph.wires.iter().filter(|w| !straight.contains(w)).map(Wire::to_string).collect();
    wires.sort();
    wires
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
    assert!(wires(&g).is_empty() && g.nodes.len() == Graph::plain().nodes.len() + 1);
    let id = g.add("clarity");
    assert!(g.slot(&id).is_some_and(|s| s.on && s.values["strength"] == 70.0));
    // One that was off in the middle of a row leaves it.
    g.put_into(&id, &wire("in:0 > out:0"));
    g.slot_mut(&id).unwrap().on = false;
    g.complete();
    assert!(!g.wires.iter().any(|w| w.touches(&id)) && g.reaches(MICROPHONE, ROOM));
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
    for wrong in ["in:1 > out:0", "in:0 > out:3", "in:0 > mixer:2", "in:0 > nothing:0", "speakers:0 > out:0"] {
        assert!(g.connect(wire(wrong)).is_err(), "{wrong}");
    }
    assert!(g.connect(wire("in:0 > mixer:1")).is_ok());
    // By hand, in the settings.
    g.wires.push(wire("mixer:0 > rn_noise:0"));
    g.wires.push(wire("in:0 > mixer:1"));
    g.complete();
    assert!(!g.reaches(MIXER, "rn_noise") && g.reaches(MIXER, ROOM));
}

#[test]
fn the_microphone_and_the_speakers_come_and_go_like_other_nodes() {
    let mut g = Graph::plain();
    g.remove(MICROPHONE);
    assert!(!g.reaches(MICROPHONE, ROOM) && g.reaches(PEOPLE, SPEAKERS));
    let id = g.add(MICROPHONE);
    assert_eq!(g.connect(wire("in:0 > out:0")), Ok(()));
    assert!(id == MICROPHONE && g.reaches(MICROPHONE, ROOM));
}

#[test]
fn there_are_not_too_many_exits() {
    let mut g = Graph::plain();
    assert_eq!([g.add(ROOM), g.add(ROOM)], ["out-2", "out-3"]);
    (0..2 * MAX_EXITS).for_each(|_| drop(g.add(ROOM)));
    assert_eq!(g.exits().count(), MAX_EXITS);
}

#[test]
fn settings_from_before_there_were_such_nodes_still_work() {
    let wires = ["in:0 > rn_noise:0", "rn_noise:0 > out:0", "people:0 > speakers:0"].map(wire).into();
    let mut g = Graph { wires, nodes: vec![slot("rn_noise")] };
    g.complete();
    assert!(g.reaches(MICROPHONE, ROOM) && g.reaches(PEOPLE, SPEAKERS));
    // Streams had no wires of their own, and were heard all the same.
    assert!(g.reaches(STREAMS, SPEAKERS) && g.wires.len() == 5 && g.nodes.len() == 6);
    // Whoever does not want that is not asked again.
    g.remove(STREAMS);
    g.complete();
    assert!(!g.reaches(STREAMS, SPEAKERS));
}

/// The kind of a node that brings sound, in stereo or not.
fn source(id: &'static str, outputs: Ports, recorded: bool) -> Kind {
    Kind { id, outputs, recorded, name: "", about: "", inputs: &[], params: &[], create: |_, _| Err("".into()) }
}

#[test]
fn what_a_plugin_brings_is_wired_up_once() {
    install();
    let mut g = Graph::plain();
    g.introduce(&source(BEEPER, MONO, false));
    assert_eq!(wires(&g), ["beeper:0 > out-2:0", "beeper:0 > speakers:0"]);
    let values =
        |g: &Graph, id: &str| [ONLY_SPEECH, ON_REQUEST].map(|switch| g.slot(id).unwrap().values.get(switch).copied());
    assert_eq!((values(&g, ROOM), values(&g, "out-2")), ([None, None], [Some(0.0), Some(0.0)]));
    // The user hears a recording anyway.
    g.introduce(&source("film", STEREO, true));
    assert!(wires(&g).ends_with(&["film:0 > out-3:1".into(), "film:1 > out-3:2".into()]) && wires(&g).len() == 4);
    assert_eq!(values(&g, "out-3"), [Some(0.0), Some(1.0)]);
    // Whoever does not want that is not asked again.
    g.remove(BEEPER);
    let before = g.clone();
    g.introduce(&source(BEEPER, MONO, false));
    g.introduce(&source("film", STEREO, true));
    g.introduce(&source(MICROPHONE, MONO, false));
    assert_eq!(g, before);
}

#[test]
fn an_exit_is_called_after_what_it_brings() {
    install();
    let mut g = Graph::plain();
    g.introduce(&source(BEEPER, MONO, false));
    assert_eq!([g.note(ROOM), g.note("out-2")], ["", "Пищалка"]);
    // With the voice, it is the voice.
    g.connect(wire("in:0 > out-2:0")).unwrap();
    assert_eq!(g.note("out-2"), "");
}
