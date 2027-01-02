//! How nodes are wired up.

mod common;

use common::*;
use sleep_media_audio::graph::{Graph, MAX_EXITS, Wire};
use sleep_plugin::sound::{Kind, MONO, Ports, Role, Route, STEREO};

/// Without those that go straight through.
fn wires(graph: &Graph) -> Vec<String> {
    let straight = direct().wires;
    let mut wires: Vec<_> = graph.wires.iter().filter(|w| !straight.contains(w)).map(Wire::to_string).collect();
    wires.sort();
    wires
}

#[test]
fn nodes_are_moved_between_wires() {
    let mut g = chain(MIC, [slot("half"), slot("gain"), slot(LISTENER), slot(BEEPER)]);
    g.put_into("gain", &wire("in:0 > half:0"));
    assert!(wires(&g).contains(&"in:0 > gain:0".into()) && wires(&g).contains(&"gain:0 > half:0".into()));
    assert!(wires(&g).contains(&"half:0 > out:0".into()));
    // It hears what it is put to, and does not cut the wire.
    g.put_into(LISTENER, &wire("gain:0 > half:0"));
    g.put_into(BEEPER, &wire("in:0 > gain:0"));
    assert_eq!(
        wires(&g),
        ["beeper:0 > gain:0", "gain:0 > half:0", "gain:0 > listener:0", "half:0 > out:0", "in:0 > gain:0"]
    );
    // Into its own wire, or one that is gone: nothing happens.
    let before = g.clone();
    g.put_into("gain", &wire("in:0 > gain:0"));
    g.put_into("gain", &wire("in:0 > out:0"));
    assert_eq!(g, before);
    g.remove("gain");
    assert!(wires(&g).contains(&"beeper:0 > listener:0".into()));
    assert!(wires(&g).contains(&"in:0 > half:0".into()));
}

#[test]
fn a_kind_may_be_added_twice_and_remembers_its_parameters() {
    let mut g = direct();
    assert_eq!([g.add("gain"), g.add("gain")], ["gain", "gain-2"]);
    g.put_into("gain", &wire("in:0 > out:0"));
    g.put_into("gain-2", &wire("people:0 > speakers:0"));
    assert_eq!(wires(&g), ["gain-2:0 > speakers:0", "gain:0 > out:0", "in:0 > gain:0", "people:0 > gain-2:0"]);
    assert_eq!(g.slot("gain-2").unwrap().kind(), "gain");
    g.slot_mut("gain-2").unwrap().values.insert("strength".into(), 70.0);
    g.remove("gain");
    g.remove("gain-2");
    assert!(wires(&g).is_empty() && g.nodes.len() == direct().nodes.len() + 1);
    let id = g.add("gain");
    assert!(g.slot(&id).is_some_and(|s| s.on && s.values["strength"] == 70.0));
    // One that was off in the middle of a row leaves it.
    g.put_into(&id, &wire("in:0 > out:0"));
    g.slot_mut(&id).unwrap().on = false;
    g.complete();
    assert!(!g.wires.iter().any(|w| w.touches(&id)) && g.reaches(MICROPHONE, ROOM));
}

#[test]
fn impossible_wires_are_refused() {
    let mut g = chain(MIC, [slot("half"), slot("gain"), slot(MIXER)]);
    g.add("unavailable");
    assert!(g.connect(wire("in:0 > unavailable:8")).is_err());
    assert!(g.connect(wire("in:0 > unavailable:7")).is_ok());
    for circle in ["gain:0 > half:0", "half:0 > half:0"] {
        assert!(g.connect(wire(circle)).unwrap_err().contains("по кругу"));
    }
    for wrong in ["in:1 > out:0", "in:0 > out:3", "in:0 > mixer:2", "in:0 > nothing:0", "speakers:0 > out:0"] {
        assert!(g.connect(wire(wrong)).is_err(), "{wrong}");
    }
    assert!(g.connect(wire("in:0 > mixer:1")).is_ok());
    // By hand, in the settings.
    g.wires.push(wire("mixer:0 > half:0"));
    g.wires.push(wire("in:0 > mixer:1"));
    g.complete();
    assert!(!g.reaches(MIXER, "half") && g.reaches(MIXER, ROOM));
}

#[test]
fn the_microphone_and_the_speakers_come_and_go_like_other_nodes() {
    let mut g = direct();
    assert!(g.reaches(MICROPHONE, ROOM) && g.reaches(PEOPLE, SPEAKERS));
    g.remove(MICROPHONE);
    assert!(!g.reaches(MICROPHONE, ROOM) && g.reaches(PEOPLE, SPEAKERS));
    let id = g.add(MICROPHONE);
    assert_eq!(g.connect(wire("in:0 > out:0")), Ok(()));
    assert!(id == MICROPHONE && g.reaches(MICROPHONE, ROOM));
}

#[test]
fn there_are_not_too_many_exits() {
    let mut g = direct();
    assert_eq!([g.add(ROOM), g.add(ROOM)], ["out-2", "out-3"]);
    (0..2 * MAX_EXITS).for_each(|_| drop(g.add(ROOM)));
    assert_eq!(g.exits().count(), MAX_EXITS);
}

#[test]
fn settings_from_before_there_were_such_nodes_still_work() {
    let wires = ["in:0 > half:0", "half:0 > out:0", "people:0 > speakers:0"].map(wire).into();
    let mut g = Graph { wires, nodes: vec![slot("half")] };
    g.complete();
    preset(&mut g, &[]);
    assert!(g.reaches(MICROPHONE, ROOM) && g.reaches(PEOPLE, SPEAKERS));
    // Streams had no wires of their own, and were heard all the same.
    assert!(g.reaches(STREAMS, SPEAKERS) && g.wires.len() == 5 && g.nodes.len() == 6);
    // Whoever does not want that is not asked again.
    g.remove(STREAMS);
    preset(&mut g, &[]);
    assert!(!g.reaches(STREAMS, SPEAKERS));
}

/// The kind of a node that brings sound, in stereo or not.
fn source(id: &'static str, outputs: Ports, recorded: bool) -> Kind {
    let role =
        Role::Source(if recorded { &[Route::Separate(1, true)] } else { &[Route::Separate(0, false), Route::Play(0)] });
    Kind { id, outputs, role, inputs: &[], ..PLAIN }
}

#[test]
fn what_a_plugin_brings_is_wired_up_once() {
    let mut g = direct();
    preset(&mut g, &[&source(BEEPER, MONO, false)]);
    assert_eq!(wires(&g), ["beeper:0 > out-2:0", "beeper:0 > speakers:0"]);
    let values =
        |g: &Graph, id: &str| [VOICE, ON_REQUEST].map(|switch| g.slot(id).unwrap().values.get(switch).copied());
    assert_eq!((values(&g, ROOM), values(&g, "out-2")), ([None, None], [Some(0.0), Some(0.0)]));
    // The user hears a recording anyway.
    preset(&mut g, &[&source("film", STEREO, true)]);
    assert!(wires(&g).ends_with(&["film:0 > out-3:1".into(), "film:1 > out-3:2".into()]) && wires(&g).len() == 4);
    assert_eq!(values(&g, "out-3"), [Some(0.0), Some(1.0)]);
    // Whoever does not want that is not asked again.
    g.remove(BEEPER);
    let before = g.clone();
    preset(&mut g, &[&source(BEEPER, MONO, false)]);
    preset(&mut g, &[&source("film", STEREO, true)]);
    preset(&mut g, &[&source(MICROPHONE, MONO, false)]);
    assert_eq!(g, before);
    g.remove(ROOM);
    preset(&mut g, &[&source("later", MONO, false)]);
    assert!(!g.slot(ROOM).unwrap().on);
}

#[test]
fn an_exit_is_called_after_what_it_brings() {
    let mut g = direct();
    preset(&mut g, &[&source(BEEPER, MONO, false)]);
    assert_eq!([g.note(ROOM), g.note("out-2")], ["", "Пищалка"]);
    // With the voice, it is the voice.
    g.connect(wire("in:0 > out-2:0")).unwrap();
    assert_eq!(g.note("out-2"), "");
}
