//! The engine reports unmodified blocks only while a plugin listens.
mod common;
use common::*;
use sleep_media_audio::{
    AudioEvent, Health, Settings,
    graph::{Graph, SPEAKERS},
};
use sleep_plugin::{
    events::Listener,
    sound::{CHUNK, Source, Work},
};
use std::sync::{Arc, mpsc};
#[test]
fn watch_a_node_and_stop() {
    let (tx, rx) = mpsc::channel();
    let listener = Listener::new(move |work: Arc<Work>| tx.send(work).unwrap());
    let mut studio = Studio::new(Settings { watchers: vec![listener.events()], ..always(chain(MIC, [slot("gain")])) });
    studio.devices.record(&[0.4; CHUNK]);
    let work = rx.try_iter().last().unwrap();
    let voice = work.voices.iter().find(|v| v.source == Source::Microphone).unwrap();
    let node = voice.nodes.iter().find(|n| &*n.node == "gain").unwrap();
    assert_eq!(node.inputs[0], [0.4; CHUNK]);
    assert_eq!(node.outputs[0], [0.2; CHUNK]);
    drop(listener);
    studio.devices.record(&[0.4; CHUNK]);
    assert!(rx.try_recv().is_err());
}
#[test]
fn nodes_get_ready_before_there_is_something_to_hear() {
    let mut studio = Studio::new(always(Graph::default()));
    let _silent = studio.engine.player(1, "Музыка".into());
    let mut healths = vec![];
    for _ in 0..200 {
        studio.play_mono();
        std::thread::sleep(std::time::Duration::from_millis(1));
        let all = studio.events().into_iter();
        healths.extend(all.filter_map(|event| match event {
            AudioEvent::Nodes(nodes) => nodes.get(SPEAKERS).copied(),
            _ => None,
        }));
    }
    assert_eq!(healths.last(), Some(&Health::Running));
}
