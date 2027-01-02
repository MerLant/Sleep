use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use sleep_audio_common::{
    AudioUi, Block, CHUNK, ExitInfo, GraphBackend, GraphService, NodeOffer, NodeState, Source, TOPIC_GRAPH,
    TOPIC_NODES, Track, Wire, Work,
};
use sleep_plugin::events::{Events, Listener};
use sleep_plugin::ext::{self, Entry, Erased};
use sleep_plugin::state::{Person, State, Track as StateTrack, Voice};
use sleep_plugin::stream::{self, Codec, Media, Packet, Received};
use sleep_plugin::ui::{Input, Place, Region, Side};
use sleep_plugin::{Action, Client};

struct FakeGraph {
    open: AtomicBool,
    next: AtomicU64,
    voices: Mutex<Vec<(u64, Source, Track)>>,
    uis: Mutex<BTreeMap<String, AudioUi>>,
    exits: Mutex<Vec<ExitInfo>>,
}

impl FakeGraph {
    fn new() -> Self {
        Self {
            open: AtomicBool::new(false),
            next: AtomicU64::new(1),
            voices: Mutex::new(vec![]),
            uis: Mutex::new(BTreeMap::new()),
            exits: Mutex::new(vec![ExitInfo { id: "out".into(), note: String::new(), group: None, on_request: false }]),
        }
    }
}

impl GraphBackend for FakeGraph {
    fn node(&self, _kind: &str) -> Option<NodeState> {
        None
    }
    fn configure(&self, _kind: &str, _param: &str, _value: f32) {}
    fn graph_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }
    fn wires(&self) -> Vec<Wire> {
        vec![]
    }
    fn exits(&self) -> Vec<ExitInfo> {
        self.exits.lock().unwrap().clone()
    }
    fn watch(&self, _listener: Events<Work>) {}
    fn add_voice(&self, source: Source, track: Track) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.voices.lock().unwrap().push((id, source, track));
        id
    }
    fn remove_voice(&self, id: u64) {
        self.voices.lock().unwrap().retain(|(v, _, _)| *v != id);
    }
    fn set_ui(&self, owner: &str, ui: AudioUi) {
        self.uis.lock().unwrap().insert(owner.into(), ui);
    }
    fn clear_ui(&self, owner: &str) {
        self.uis.lock().unwrap().remove(owner);
    }
}

#[test]
fn loopback_sends_encoded_packets_to_local_player_instead_of_room() {
    let (tx, rx) = mpsc::channel();
    let listener = Listener::new(move |action| drop(tx.send(action)));
    let client = Client::new(listener.events(), PathBuf::new(), PathBuf::new());
    let mut plugin = sleep_plugin_channel::open(client.clone()).unwrap();
    let graph = Arc::new(FakeGraph::new());

    let mut offered = false;
    while let Ok(action) = rx.try_recv() {
        match action {
            Action::Ext(ext::Action::Provide { topic, data, .. }) if topic == TOPIC_NODES => {
                let offer = unsafe { data.downcast_ref::<NodeOffer>() };
                assert!(!offer.kinds.is_empty());
                offered = true;
            }
            Action::Ext(ext::Action::Watch { topic, listener, .. }) if topic == TOPIC_GRAPH => {
                let data = Arc::new(Erased::new(GraphService(graph.clone())));
                listener.send(vec![Entry { plugin: "audio-graph".into(), data }]);
            }
            _ => {}
        }
    }
    assert!(offered);

    // Off the sound page: no UI attached.
    plugin.view();
    assert!(!graph.uis.lock().unwrap().contains_key("channel"));

    // Open sound page and start loopback via the attached AudioUi callback.
    graph.open.store(true, Ordering::Relaxed);
    plugin.view();
    let on_input = graph.uis.lock().unwrap().get("channel").and_then(|u| u.on_input.clone()).expect("channel ui");
    on_input("check", Input::Click);
    let local_source = graph.voices.lock().unwrap()[0].1;
    assert!(matches!(local_source, Source::Local(_)));

    // Outgoing node routes packets into the loopback receiver, which Incoming decodes.
    let mut out = (sleep_plugin_channel::NODES[2].create)(Path::new(""), Source::Microphone).unwrap();
    out.configure(&[1.0, 0.0]);
    let mut loopback_in = (sleep_plugin_channel::NODES[0].create)(Path::new(""), local_source).unwrap();
    let tone = std::array::from_fn(|i| (i as f32 * 0.1).sin() * 0.3);
    let inputs = [tone, [0.0; CHUNK], [0.0; CHUNK]];
    let mut peak = 0.0f32;
    for _ in 0..30 {
        let mut block = Block::new(&inputs, &mut []);
        block.slot = "out";
        out.process(&mut block).unwrap();
        let mut outputs = [[0.0; CHUNK]];
        loopback_in.process(&mut Block::new(&[], &mut outputs)).unwrap();
        peak = peak.max(outputs[0].iter().map(|s| s.abs()).fold(0.0, f32::max));
    }
    assert!(peak > 0.05, "loopback should deliver decoded audio, peak={peak}");

    // Closing the sound page drops the loopback voice and restores normal WebRTC publishing.
    graph.open.store(false, Ordering::Relaxed);
    plugin.view();
    assert!(graph.voices.lock().unwrap().is_empty());

    // Publish an exit in a room and verify packets go out over stream::Feed.
    client.set_state(Arc::new(State { room: Some(10), connected: true, ..Default::default() }));
    plugin.view();
    let feed = rx
        .try_iter()
        .find_map(|a| match a {
            Action::Stream(stream::Action::Publish { feed, .. }) => Some(feed),
            _ => None,
        })
        .expect("expected stream publish");
    let (ptx, prx) = mpsc::channel();
    feed.attach(move |m| {
        if let Media::Packet { data, .. } = m {
            let _ = ptx.send(data.to_vec());
        }
    });
    for _ in 0..4 {
        let mut block = Block::new(&inputs, &mut []);
        block.slot = "out";
        out.process(&mut block).unwrap();
    }
    assert!(prx.try_recv().is_ok());

    // Per-person volumes scale decoded audio and persist on disk.
    let dir = std::env::temp_dir().join(format!("sleep-channel-vol-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let client = Client::new(listener.events(), PathBuf::new(), dir.clone());
    let mut plugin = sleep_plugin_channel::open(client.clone()).unwrap();
    while let Ok(action) = rx.try_recv() {
        if let Action::Ext(ext::Action::Watch { topic, listener, .. }) = action
            && topic == TOPIC_GRAPH
        {
            let data = Arc::new(Erased::new(GraphService(graph.clone())));
            listener.send(vec![Entry { plugin: "audio-graph".into(), data }]);
        }
    }
    let voice = Voice {
        room: 10,
        speaking: false,
        muted: false,
        deafened: false,
        tracks: vec![
            StateTrack { name: "mic".into(), codec: Codec::Opus, on_request: false, group: None, note: String::new() },
            StateTrack { name: "pad".into(), codec: Codec::Opus, on_request: false, group: None, note: "pad".into() },
        ],
    };
    let person = Person { id: 2, name: "Peer".into(), online: true, voice: Some(voice) };
    client.set_state(Arc::new(State {
        server: "https://a".into(),
        me: Some(1),
        room: Some(10),
        connected: true,
        people: vec![person],
        ..Default::default()
    }));
    let parts = plugin.view();
    assert!(parts.iter().any(|p| p.place == Place::At(Region::PersonMenu(2), Side::After)));

    // Collect Receive callbacks registered by Monitor for user 2's tracks.
    let mut receivers = BTreeMap::new();
    while let Ok(action) = rx.try_recv() {
        if let Action::Stream(stream::Action::Receive { user: 2, track, sink }) = action {
            receivers.insert(track, sink);
        }
    }
    assert!(receivers.contains_key("mic") && receivers.contains_key("pad"));

    let mut encoded = vec![];
    for _ in 0..30 {
        let mut block = Block::new(&inputs, &mut []);
        block.slot = "out";
        out.process(&mut block).unwrap();
    }
    while let Ok(data) = prx.try_recv() {
        encoded.push(data);
    }
    assert!(!encoded.is_empty());

    // Find the voice sources added for user 2 and create Incoming nodes for them.
    let voices = graph.voices.lock().unwrap().clone();
    let mic_src = voices.iter().find(|(_, s, t)| matches!(s, Source::Person(2, _)) && *t == Track::People).unwrap().1;
    let pad_src = voices.iter().find(|(_, s, t)| matches!(s, Source::Person(2, _)) && *t == Track::Streams).unwrap().1;
    let mut mic_in = (sleep_plugin_channel::NODES[0].create)(Path::new(""), mic_src).unwrap();
    let mut pad_in = (sleep_plugin_channel::NODES[0].create)(Path::new(""), pad_src).unwrap();

    let feed_and_peak = |name: &str, node: &mut Box<dyn sleep_audio_common::Node>| {
        let sink = &receivers[name];
        for (i, p) in encoded.iter().enumerate() {
            sink.send(Received::Packet(Packet {
                time: (i * 960) as u64,
                data: Arc::from(p.as_slice()),
                keyframe: false,
                contiguous: true,
            }));
        }
        let mut peak = 0.0f32;
        for _ in 0..encoded.len() * 2 + 10 {
            let mut outputs = [[0.0; CHUNK]];
            node.process(&mut Block::new(&[], &mut outputs)).unwrap();
            peak = peak.max(outputs[0].iter().map(|s| s.abs()).fold(0.0, f32::max));
        }
        peak
    };

    plugin.input("vol:2:", Input::Value(0.0));
    assert_eq!(feed_and_peak("mic", &mut mic_in), 0.0);
    assert!(feed_and_peak("pad", &mut pad_in) > 0.05);

    // Persisted across restart, and scoped to the server.
    let mut plugin = sleep_plugin_channel::open(client.clone()).unwrap();
    assert_eq!(feed_and_peak("mic", &mut mic_in), 0.0);
    client.set_state(Arc::new(State { server: "https://b".into(), ..(*client.state()).clone() }));
    plugin.view();
    assert!(feed_and_peak("mic", &mut mic_in) > 0.05);
    client.set_state(Arc::new(State { server: "https://a".into(), ..(*client.state()).clone() }));
    plugin.view();
    plugin.input("rst:2:", Input::Click);
    assert!(feed_and_peak("mic", &mut mic_in) > 0.05);
    let _ = std::fs::remove_dir_all(&dir);
}
