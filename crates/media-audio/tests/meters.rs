//! What the user sees of the nodes at work.

mod common;

use std::sync::Arc;

use common::*;
use sleep_media_audio::graph::{Graph, PEOPLE, ROOM, SPEAKERS, Track};
use sleep_media_audio::{
    AudioEvent, CLARITY, Delay, Health, Lag, Meters, NodeMeter, RNNOISE, Readings, Settings, Timing,
};

fn meters(studio: &Studio) -> Vec<Meters> {
    let of = |e| if let AudioEvent::Meters(m) = e { Some(m) } else { None };
    studio.events().into_iter().filter_map(of).collect()
}

/// 20 ms for the microphone and the speakers, and a packet from each of these people.
fn pass(studio: &mut Studio, from: &[i64], (time, data): &Packet) {
    from.iter().for_each(|id| studio.player(*id).play(*time, data.clone()));
    studio.devices.record(&[0.0; FRAME]);
    (0..2).for_each(|_| drop(studio.play()));
}

#[test]
fn they_come_ten_times_a_second_while_somebody_looks() {
    let graph = chain(Track::People, [slot(CLARITY)]);
    let mut studio = Studio::new(Settings { graph, ..Settings::default() });
    let packets = spoken(300.0, 0.3, 60);
    let mut look = |metered, part: &[Packet]| {
        studio.change(|s| s.metered = metered);
        part.iter().for_each(|p| pass(&mut studio, &[1], p));
        let of = |track| move |m: &&Meters| m.track == track;
        let all = meters(&studio);
        // Also of a voice that was there before.
        assert!(all.iter().filter(of(Track::People)).all(|m| m.nodes.iter().any(|n| &*n.id == CLARITY)));
        Track::ALL.map(|track| all.iter().filter(of(track)).count())
    };
    assert_eq!(look(false, &packets[..20]), [0; 3]);
    assert_eq!(look(true, &packets[20..40]), [4; 3]);
    assert_eq!(look(false, &packets[40..]), [0; 3]);
}

#[test]
fn voices_are_added_up_and_silence_keeps_the_times() {
    let graph = chain(Track::People, [slot(RNNOISE), slot(CLARITY)]);
    let mut studio = Studio::new(Settings { graph, metered: true, ..Settings::default() });
    for packet in &spoken(300.0, 0.3, 50) {
        pass(&mut studio, &[1, 2], packet);
    }
    let last = |studio: &Studio| meters(studio).into_iter().rfind(|m| m.track == Track::People).unwrap();
    let both = last(&studio);
    assert_eq!(both.nodes.iter().map(|n| &*n.id).collect::<Vec<_>>(), [PEOPLE, RNNOISE, CLARITY, SPEAKERS]);
    let noise = &both.nodes[1];
    assert!(noise.timing.mean > 0.0 && noise.timing.peak >= noise.timing.mean);
    assert!((noise.input - 0.3).abs() < 0.05 && both.nodes[3].input > 0.0, "{both:?}");
    assert_eq!((noise.health, noise.delay), (Health::Running, Some(Delay::Measuring)));
    let sum = both.detector.mean + both.nodes.iter().map(|n| n.timing.mean).sum::<f32>();
    assert!((both.total.mean - sum).abs() < 1e-3);

    let silence = |studio: &mut Studio| {
        (0..100).for_each(|_| drop(studio.play()));
        last(studio)
    };
    let (before, after) = (silence(&mut studio), silence(&mut studio));
    assert!(before.nodes[1].timing.mean > 0.0 && before.nodes[1].timing == after.nodes[1].timing);
    assert_eq!(after.nodes[1].input, 0.0);
}

#[test]
fn what_has_no_output_has_no_delay() {
    let graph = chain(MIC, [slot(CLARITY), listener(4)]);
    let mut studio = Studio::new(Settings { graph, metered: true, ..Settings::default() });
    let meters = studio.meters();
    let of = |id: &str| meters.nodes.iter().find(|n| &*n.id == id).unwrap();
    assert_eq!((of(CLARITY).delay, of(LISTENER).delay), (Some(Delay::Measuring), None));
    assert_eq!(of(LISTENER).output, 0.0);
}

// ---- put together ----

fn graph(wires: &[&str]) -> Graph {
    Graph { wires: wires.iter().map(|w| wire(w)).collect(), nodes: vec![] }
}

fn node(id: &str, health: Health, ms: f32, delay: Delay) -> NodeMeter {
    NodeMeter {
        id: Arc::from(id),
        health,
        timing: Timing { mean: ms, peak: ms },
        input: ms / 10.0,
        output: 0.0,
        delay: Some(delay),
    }
}

fn of(track: Track, ms: f32, nodes: Vec<NodeMeter>) -> Meters {
    Meters { track, nodes, detector: Timing::default(), total: Timing { mean: ms, peak: ms } }
}

#[test]
fn delays_add_up_along_every_way() {
    let nodes = [("a", Delay::Ms(10.0)), ("b", Delay::Ms(36.0)), ("new", Delay::Measuring)];
    let mut all = Readings::default();
    all.insert(of(MIC, 1.0, nodes.map(|(id, delay)| node(id, Health::Running, 1.0, delay)).into()));
    let lag = |wires: &[&str]| all.way(&graph(wires), MIC, ROOM).unwrap().lag;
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
    let one = |track, health, ms, delay| of(track, ms, vec![node("a", health, ms, delay)]);
    let mut all = Readings::default();
    let g = graph(&["in:0 > a:0", "a:0 > out:0"]);
    assert!(all.node("a").is_none() && all.way(&g, MIC, ROOM).is_none());
    all.insert(one(MIC, Health::Running, 1.0, Delay::Measuring));
    assert_eq!(all.way(&g, MIC, ROOM).unwrap().lag, Lag::Unknown);
    all.insert(one(Track::People, Health::Running, 2.0, Delay::Ms(10.0)));
    let both = all.node("a").unwrap();
    assert_eq!((both.timing.mean, both.input, both.delay), (3.0, 0.2, Some(Delay::Ms(10.0))));
    let way = all.way(&g, MIC, ROOM).unwrap();
    assert_eq!((way.total.mean, way.lag), (1.0, Lag::Known { shortest: 10.0, longest: 10.0 }));
    // One that has failed is passed by.
    all.insert(one(Track::People, Health::Failed, 2.0, Delay::Ms(10.0)));
    assert_eq!(all.node("a").unwrap().health, Health::Failed);
    assert_eq!(all.way(&g, MIC, ROOM).unwrap().lag, Lag::Known { shortest: 0.0, longest: 0.0 });
}

#[test]
fn nodes_get_ready_before_there_is_something_to_hear() {
    let mut studio = Studio::new(Settings { metered: true, ..always(Graph::plain()) });
    let _silent = studio.engine.player(Track::Streams, 1, None).unwrap();
    let mut healths = vec![];
    for _ in 0..200 {
        studio.play_mono();
        std::thread::sleep(std::time::Duration::from_millis(1));
        let all = meters(&studio).into_iter().filter(|m| m.track == Track::Streams);
        healths.extend(all.flat_map(|m| m.nodes).filter(|n| &*n.id == SPEAKERS).map(|n| n.health));
    }
    assert_eq!(healths.last(), Some(&Health::Running));
}
