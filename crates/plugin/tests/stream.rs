use std::sync::mpsc;

use sleep_plugin::events::Listener;
use sleep_plugin::stream::*;
use sleep_plugin::{Action as Any, Client};

#[test]
fn a_stream_lasts_until_one_side_ends_it() {
    let (tx, actions) = mpsc::channel();
    let listener = Listener::new(move |a| drop(tx.send(a)));
    let client = Client::new(listener.events(), "".into(), "".into());
    let content = Content::Picture(Codec::Av1);
    let start = || {
        let outgoing = client.stream().start(7, content, "mine");
        let Ok(Any::Stream(Action::Start { room: 7, content: c, note, feed })) = actions.try_recv() else {
            panic!("no stream")
        };
        assert_eq!((c, note.as_str()), (content, "mine"));
        (outgoing, feed)
    };
    let (outgoing, feed) = start();
    let needs = Needs { most: 9, least: 3 };
    // The client is not ready yet; it learns only what it cannot do without.
    outgoing.needs(needs);
    outgoing.picture(0, &[1]);
    let (tx, got) = mpsc::channel();
    feed.attach(move |media| drop(tx.send(format!("{media:?}"))));
    assert!(outgoing.wants_keyframe() && !outgoing.wants_keyframe());
    outgoing.picture(5, &[2]);
    outgoing.clone().sound(&[0.5; 2]);
    outgoing.sound(&[]);
    let expected = [Media::Needs(needs), Media::Picture { time: 5, data: &[2] }, Media::Sound(&[0.5; 2])];
    assert_eq!(got.try_iter().collect::<Vec<_>>(), expected.map(|m| format!("{m:?}")));
    assert_eq!(outgoing.bitrate(), FIRST_BITRATE);
    feed.set_bitrate(5);
    assert_eq!(outgoing.bitrate(), 5);

    // The client ends it.
    assert!(!outgoing.is_over());
    drop(feed);
    outgoing.picture(6, &[3]);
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
        let incoming = client.stream().receive(7, 3, get);
        let Ok(Any::Stream(Action::Receive { user: 7, stream: 3, sink })) = actions.try_recv() else {
            panic!("not asked")
        };
        (incoming, sink, got)
    };
    let left = |id| matches!(actions.try_recv(), Ok(Any::Stream(Action::Leave(of))) if of == id);

    let (incoming, sink, got) = start();
    // The client is not ready yet; it learns only what it cannot do without.
    incoming.set_volume(0.5);
    incoming.request_keyframe();
    let (tx, asked) = mpsc::channel();
    sink.attach(move |ask| tx.send(ask).unwrap_or_default());
    incoming.request_keyframe();
    incoming.set_volume(2.0);
    assert_eq!(asked.try_iter().collect::<Vec<_>>(), [Ask::Volume(0.5), Ask::Keyframe, Ask::Volume(2.0)]);
    let picture = Picture { time: 1, data: [1].into(), keyframe: true, contiguous: true };
    sink.send(Received::Picture(picture.clone()));
    // The client ends it.
    drop(sink);
    assert!(incoming.is_over() && asked.recv().is_err());
    assert_eq!(got.try_iter().collect::<Vec<_>>(), [Received::Picture(picture), Received::Ended]);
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
