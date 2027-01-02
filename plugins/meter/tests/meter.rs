use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use sleep_audio_common::{
    AudioUi, CHUNK, Exit, ExitInfo, GraphBackend, GraphService, NodeState, Port, Ran, Role, Route, SCHEMA, Source,
    TOPIC_GRAPH, Track, Voice, Wire, Work,
};
use sleep_plugin::events::{Events, Listener};
use sleep_plugin::ext::{Entry, Erased};
use sleep_plugin::state::State;
use sleep_plugin::{Action, Client, ui};

#[derive(Default)]
struct FakeGraph {
    open: AtomicBool,
    wires: Mutex<Vec<Wire>>,
    watcher: Mutex<Option<Events<Work>>>,
    ui: Mutex<Option<AudioUi>>,
}

impl GraphBackend for FakeGraph {
    fn node(&self, _: &str) -> Option<NodeState> {
        None
    }
    fn configure(&self, _: &str, _: &str, _: f32) {}
    fn graph_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }
    fn wires(&self) -> Vec<Wire> {
        self.wires.lock().unwrap().clone()
    }
    fn exits(&self) -> Vec<ExitInfo> {
        vec![]
    }
    fn watch(&self, listener: Events<Work>) {
        *self.watcher.lock().unwrap() = Some(listener);
    }
    fn add_voice(&self, _: Source, _: Track) -> u64 {
        0
    }
    fn remove_voice(&self, _: u64) {}
    fn set_ui(&self, _: &str, ui: AudioUi) {
        *self.ui.lock().unwrap() = Some(ui);
    }
    fn clear_ui(&self, _: &str) {
        *self.ui.lock().unwrap() = None;
    }
}

#[test]
fn watches_only_while_visible_and_draws_the_right_card() {
    let (tx, rx) = mpsc::channel();
    let listener = Listener::new(move |action| {
        let _ = tx.send(action);
    });
    let client = Client::new(listener.events(), Default::default(), Default::default());
    client.set_state(Arc::new(State::default()));
    let mut panel = (sleep_plugin_meter::SLEEP_PLUGIN.exports.open)(client.clone()).unwrap();
    let Action::Ext(sleep_plugin::ext::Action::Watch { topic: TOPIC_GRAPH, schema: SCHEMA, listener: ext_watch }) =
        rx.try_recv().unwrap()
    else {
        panic!("expected graph watch")
    };
    let fake = Arc::new(FakeGraph::default());
    ext_watch.send(vec![Entry { plugin: "audio-graph".into(), data: Arc::new(Erased::new(GraphService(fake.clone()))) }]);

    assert!(panel.view().is_empty());
    assert!(fake.watcher.lock().unwrap().is_none());

    let port = |id: &str| Port { node: id.into(), number: 0 };
    *fake.wires.lock().unwrap() = vec![Wire { from: port("in"), to: port("out") }];
    fake.open.store(true, Ordering::Relaxed);
    panel.view();

    let watch = fake.watcher.lock().unwrap().clone().expect("meter should watch");
    let input = Role::Input(Track::Microphone, Route::Send(0));
    let output = Role::Exit(&Exit { on_request: None, media: &[] });
    let ran = |node: &str, role, took, outputs| Ran { node: node.into(), role, took, inputs: vec![], outputs };
    let nodes = vec![
        ran("in", input, Duration::from_micros(20), vec![[0.4; CHUNK]]),
        ran("out", output, Duration::ZERO, vec![]),
    ];
    let work: Work = Arc::new([Voice { id: 0, source: Source::Microphone, track: Track::Microphone, nodes }]);
    rx.try_iter().for_each(drop);
    for _ in 0..10 {
        watch.send(work.clone());
    }
    while let Ok(a) = rx.recv_timeout(Duration::from_secs(2)) {
        if matches!(a, Action::Ui(ui::Action::Redraw)) {
            break;
        }
    }
    panel.view();
    let ui = fake.ui.lock().unwrap().clone().expect("meter should publish ui");
    assert!(ui.cards.contains_key("in"));
    assert!(!ui.after_graph.is_empty());

    fake.open.store(false, Ordering::Relaxed);
    panel.view();
    assert!(!watch.is_heard());
    assert!(fake.ui.lock().unwrap().is_none());
}
