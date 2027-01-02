use sleep_plugin::{
    Client,
    sound::{Source, Voice, Work},
    state::Wire,
    ui::{self, Region},
};
use std::sync::{Arc, mpsc};
#[test]
fn watches_only_while_visible_and_draws_the_right_card() {
    use sleep_plugin::{
        Action,
        events::Listener,
        sound::{self, CHUNK, Ran},
        state::{Port, State},
        ui::{Place, Side},
    };
    use std::time::Duration;
    let (tx, rx) = mpsc::channel();
    let listener = Listener::new(move |action| tx.send(action).unwrap());
    let client = Client::new(listener.events(), Default::default(), Default::default());
    let mut panel = (sleep_plugin_meter::SLEEP_PLUGIN.exports.open)(client.clone()).unwrap();
    assert!(panel.view().is_empty() && rx.try_recv().is_err());
    let port = |id: &str| Port { node: id.into(), number: 0 };
    client.set_state(Arc::new(State {
        graph: true,
        wires: vec![Wire { from: port("in"), to: port("out") }],
        ..Default::default()
    }));
    panel.view();
    let Action::Sound(sound::Action::Watch(watch)) = rx.try_recv().unwrap() else { panic!() };
    let input = sound::Role::Input(sound::Track::Microphone, sound::Route::Send(0));
    let output =
        sound::Role::Exit(&sound::Exit { codec: sound::Codec::Opus, bitrate: 128_000, on_request: None, media: &[] });
    let ran = |node: &str, role, took, outputs| Ran { node: node.into(), role, took, inputs: vec![], outputs };
    let nodes = vec![
        ran("in", input, Duration::from_micros(20), vec![[0.4; CHUNK]]),
        ran("out", output, Duration::ZERO, vec![]),
    ];
    let work: Work = Arc::new([Voice { id: 0, source: Source::Microphone, track: sound::Track::Microphone, nodes }]);
    for _ in 0..10 {
        watch.send(work.clone());
    }
    assert!(matches!(rx.recv_timeout(Duration::from_secs(2)), Ok(Action::Ui(ui::Action::Redraw))));
    let parts = panel.view();
    assert_eq!(parts[0].place, Place::At(Region::Card("in".into()), Side::After));
    assert_eq!(parts[2].place, Place::At(Region::Graph, Side::After));
    client.set_state(Default::default());
    assert!(panel.view().is_empty() && !watch.is_heard());
}
