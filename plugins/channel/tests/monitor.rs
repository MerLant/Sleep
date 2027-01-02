use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use sleep_plugin::events::Listener;
use sleep_plugin::sound::{self, Block, CHUNK, Packet, Source};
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
    let Action::Sound(sound::Action::Play { note, sink }) = rx.try_recv().unwrap() else {
        panic!("expected Action::Play");
    };
    assert!(note.is_empty());

    let (pkt_tx, pkt_rx) = mpsc::channel::<Packet>();
    sink.attach(move |p| drop(pkt_tx.send(p)));

    // Outgoing node routes packets into the loopback player instead of `block.packets`.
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
    assert!(pkt_rx.try_recv().is_ok());

    // Closing the sound page stops loopback and restores normal packet emission.
    client.set_state(Arc::new(State { graph: false, ..Default::default() }));
    assert!(plugin.view().is_empty());
    assert!(matches!(rx.try_recv(), Ok(Action::Sound(sound::Action::StopPlay(id))) if id == sink.id()));
    drop(sink);

    let mut sent = vec![];
    for _ in 0..2 {
        let mut block = Block::new(&inputs, &mut []);
        out.process(&mut block).unwrap();
        sent.extend(block.packets);
    }
    assert_eq!(sent.len(), 1);
}
