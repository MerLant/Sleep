use std::sync::mpsc;

use sleep_plugin::events::Listener;
use sleep_plugin::stream::*;
use sleep_plugin::{Action as Any, Client};

fn publish_spec(note: &str) -> Publish {
    Publish {
        room: 7,
        name: String::new(),
        codec: Codec::Av1,
        on_request: true,
        group: None,
        note: note.into(),
        confirm_leave: None,
    }
}

#[test]
fn a_stream_lasts_until_one_side_ends_it() {
    let (tx, actions) = mpsc::channel();
    let listener = Listener::new(move |a| drop(tx.send(a)));
    let client = Client::new(listener.events(), "".into(), "".into());
    let start = || {
        let outgoing = client.stream().publish(publish_spec("mine"));
        let Ok(Any::Stream(Action::Publish { spec, feed })) = actions.try_recv() else {
            panic!("no stream")
        };
        assert_eq!((spec.room, spec.codec, spec.note.as_str()), (7, Codec::Av1, "mine"));
        (outgoing, feed)
    };
    let (outgoing, feed) = start();
    // The client is not ready yet; desired bitrate is replayed on attach.
    outgoing.set_desired_bitrate(9);
    outgoing.send(0, &[1]);
    let (tx, got) = mpsc::channel();
    feed.attach(move |media| drop(tx.send(format!("{media:?}"))));
    assert!(outgoing.wants_keyframe() && !outgoing.wants_keyframe());
    outgoing.send(5, &[2]);
    let expected = [Media::DesiredBitrate(9), Media::Packet { time: 5, data: &[2] }];
    assert_eq!(got.try_iter().collect::<Vec<_>>(), expected.map(|m| format!("{m:?}")));
    assert_eq!(outgoing.uplink_bps(), None);
    feed.set_uplink(Some(500_000));
    assert_eq!(outgoing.uplink_bps(), Some(500_000));
    assert_eq!(outgoing.viewer_limit_bps(), None);
    feed.set_viewer_limit(Some(300_000));
    assert_eq!(outgoing.viewer_limit_bps(), Some(300_000));

    // The client ends it.
    assert!(!outgoing.is_over());
    drop(feed);
    outgoing.send(6, &[3]);
    assert!(outgoing.is_over() && got.recv().is_err() && actions.try_recv().is_err());

    // The plugin ends it.
    let (outgoing, feed) = start();
    let clone = outgoing.clone();
    drop(outgoing);
    assert!(actions.try_recv().is_err());
    drop(clone);
    assert!(matches!(actions.try_recv(), Ok(Any::Stream(Action::End(id))) if id == feed.id()));
}

#[test]
fn what_others_stream_comes_until_one_side_ends_it() {
    let (tx, actions) = mpsc::channel();
    let listener = Listener::new(move |a| drop(tx.send(a)));
    let client = Client::new(listener.events(), "".into(), "".into());
    let start = || {
        let (tx, got) = mpsc::channel();
        let get = move |received| {
            assert!(received != Received::Paused(false), "expected in this test");
            drop(tx.send(received));
        };
        let incoming = client.stream().receive(7, "3", get);
        let Ok(Any::Stream(Action::Receive { user: 7, track, sink })) = actions.try_recv() else {
            panic!("not asked")
        };
        assert_eq!(track, "3");
        (incoming, sink, got)
    };
    let left = |id| matches!(actions.try_recv(), Ok(Any::Stream(Action::Leave(of))) if of == id);

    let (incoming, sink, got) = start();
    incoming.request_keyframe();
    let (tx, asked) = mpsc::channel();
    sink.attach(move || tx.send(()).unwrap_or_default());
    incoming.request_keyframe();
    assert_eq!(asked.try_iter().count(), 1);
    let packet = Packet { time: 1, data: [1].into(), keyframe: true, contiguous: true };
    sink.send(Received::Packet(packet.clone()));
    // The client ends it.
    drop(sink);
    assert!(incoming.is_over() && asked.recv().is_err());
    assert_eq!(got.try_iter().collect::<Vec<_>>(), [Received::Packet(packet), Received::Ended]);
    let id = incoming.id();
    drop(incoming);
    assert!(left(id));

    // The plugin ends it: nothing comes any more.
    let (incoming, sink, got) = start();
    drop(incoming);
    sink.send(Received::Paused(true));
    assert!(left(sink.id()) && got.recv().is_err());

    // It fails, which is no harm to the client.
    let (incoming, sink, got) = start();
    sink.send(Received::Paused(false));
    sink.send(Received::Paused(true));
    assert!(incoming.is_over() && left(sink.id()) && got.try_recv().is_err());
}
