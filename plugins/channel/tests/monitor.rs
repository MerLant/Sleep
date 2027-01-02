use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use sleep_plugin::events::Listener;
use sleep_plugin::sound::{self, Block, CHUNK, Source};
use sleep_plugin::state::State;
use sleep_plugin::ui::Input;
use sleep_plugin::{Action, Client};

#[test]
fn loopback_sends_encoded_packets_to_local_player_instead_of_room() {
    let (tx, rx) = mpsc::channel();
    let listener = Listener::new(move |action| drop(tx.send(action)));
    let client = Client::new(listener.events(), PathBuf::new(), PathBuf::new());
    let mut plugin = sleep_plugin_channel::open(client.clone()).unwrap();
    assert!(matches!(rx.try_recv(), Ok(Action::Sound(sound::Action::Offer(_)))));

    // Off the sound page: nothing drawn.
    client.set_state(Arc::new(State { graph: false, ..Default::default() }));
    assert!(plugin.view().is_empty());

    // Open sound page and start loopback.
    client.set_state(Arc::new(State { graph: true, ..Default::default() }));
    assert!(!plugin.view().is_empty());
    plugin.input("check", Input::Click);
    let Action::Sound(sound::Action::Play { note, packets }) = rx.try_recv().unwrap() else {
        panic!("expected Action::Play");
    };
    assert!(note.is_empty());

    // Outgoing node routes packets into the loopback receiver instead of `block.packets`.
    let out_kind = &sleep_plugin_channel::NODES[2];
    let mut out = (out_kind.create)(Path::new(""), Source::Microphone).unwrap();
    out.configure(&[1.0, 0.0]);
    let inputs = [[0.2; CHUNK], [0.0; CHUNK], [0.0; CHUNK]];
    for _ in 0..2 {
        let mut block = Block::new(&inputs, &mut []);
        out.process(&mut block).unwrap();
        assert!(block.packets.is_empty());
        assert!(!block.speaking);
    }
    assert!(packets.try_recv().is_ok());

    // Closing the sound page drops the sender and restores normal packet emission.
    client.set_state(Arc::new(State { graph: false, ..Default::default() }));
    assert!(plugin.view().is_empty());
    assert!(matches!(packets.try_recv(), Err(mpsc::TryRecvError::Disconnected)));

    let mut sent = vec![];
    for _ in 0..2 {
        let mut block = Block::new(&inputs, &mut []);
        out.process(&mut block).unwrap();
        sent.extend(block.packets);
    }
    assert_eq!(sent.len(), 1);

    // Per-person volumes scale decoded audio and persist on disk.
    let dir = std::env::temp_dir().join(format!("sleep-channel-vol-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let client = Client::new(listener.events(), PathBuf::new(), dir.clone());
    let mut plugin = sleep_plugin_channel::open(client.clone()).unwrap();
    let voice = sleep_plugin::state::Voice {
        room: 10, speaking: false, muted: false, deafened: false, streams: vec![], audio: vec![String::new()],
    };
    let person = sleep_plugin::state::Person { id: 2, name: "Peer".into(), online: true, voice: Some(voice) };
    client.set_state(Arc::new(State { server: "https://a".into(), me: Some(1), room: Some(10), people: vec![person], ..Default::default() }));
    assert!(plugin.view().iter().any(|p| p.place == sleep_plugin::ui::Place::At(sleep_plugin::ui::Region::PersonMenu(2), sleep_plugin::ui::Side::After)));

    let tone = std::array::from_fn(|i| (i as f32 * 0.1).sin() * 0.3);
    let inputs = [tone, [0.0; CHUNK], [0.0; CHUNK]];
    let mut packets = vec![];
    for _ in 0..30 {
        let mut block = Block::new(&inputs, &mut []);
        out.process(&mut block).unwrap();
        packets.extend(block.packets);
    }
    let decode_peak = |note: &str| {
        let mut inc = (sleep_plugin_channel::NODES[0].create)(Path::new(""), Source::Person(2)).unwrap();
        packets.iter().fold(0.0f32, |peak, p| {
            let mut outputs = [[0.0; CHUNK]];
            let mut block = Block { note, packets: vec![p.clone()], ..Block::new(&[], &mut outputs) };
            inc.process(&mut block).unwrap();
            peak.max(outputs[0].iter().map(|s| s.abs()).fold(0.0, f32::max))
        })
    };
    plugin.input("vol:2:", Input::Value(0.0));
    assert!(decode_peak("") == 0.0 && decode_peak("pad") > 0.1);
    // Persisted across restart, and scoped to the server.
    let mut plugin = sleep_plugin_channel::open(client.clone()).unwrap();
    assert_eq!(decode_peak(""), 0.0);
    client.set_state(Arc::new(State { server: "https://b".into(), ..(*client.state()).clone() }));
    plugin.view();
    assert!(decode_peak("") > 0.1);
    client.set_state(Arc::new(State { server: "https://a".into(), ..(*client.state()).clone() }));
    plugin.view();
    plugin.input("rst:2:", Input::Click);
    assert!(decode_peak("") > 0.1);
    let _ = std::fs::remove_dir_all(&dir);
}
