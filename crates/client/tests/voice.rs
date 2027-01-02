//! What goes to the WebRTC connection, and what plugins get of it, without a network or devices.

use sleep_client::voice::Voice;
use sleep_media_core::{EncodedFrame, PeerCommand};
use sleep_plugin::Client;
use sleep_plugin::events::Listener;
use sleep_plugin::stream::{self, Action, Feed, Outgoing, Packet, Publish, Received};
use sleep_protocol::{ChannelId, Codec, Track, TrackInfo, TrackSpec, UserId};
use tokio::sync::mpsc::unbounded_channel;

/// Both ends of a published track.
fn start() -> (Outgoing, Feed) {
    let (tx, actions) = std::sync::mpsc::channel();
    let listener = Listener::new(move |a| drop(tx.send(a)));
    let client = Client::new(listener.events(), "".into(), "".into());
    let outgoing = client.stream().publish(Publish {
        room: 1,
        name: String::new(),
        codec: stream::Codec::H264,
        on_request: true,
        group: None,
        note: String::new(),
        confirm_leave: None,
    });
    let Ok(sleep_plugin::Action::Stream(Action::Publish { feed, .. })) = actions.recv() else { panic!("no stream") };
    (outgoing, feed)
}

const ME: UserId = UserId(5);

fn spec(name: &str, codec: Codec) -> TrackSpec {
    TrackSpec { group: None, name: name.into(), codec, on_request: codec.is_video(), note: String::new() }
}

fn info(mid: &str, user: UserId, name: &str) -> TrackInfo {
    TrackInfo { mid: mid.into(), note: "pad".into(), track: Track { user_id: user, name: name.into() } }
}

fn describe(command: PeerCommand) -> String {
    match command {
        PeerCommand::DesiredBitrate(bitrate) => format!("wants {bitrate}"),
        PeerCommand::Send(mid, codec, f) => format!("{mid} {codec:?} at {}", f.time),
        PeerCommand::RequestKeyframe(mid) => format!("keyframe of {mid}"),
        PeerCommand::Offer(_) => "offer".into(),
        _ => "something else".into(),
    }
}

#[test]
fn tracks_go_out_until_they_are_stopped() {
    let (peer, mut sent) = unbounded_channel();
    let mut voice = Voice::new(ChannelId(1), ME, peer);
    let mut sent = || std::iter::from_fn(|| sent.try_recv().ok()).map(describe).collect::<Vec<_>>();
    let (first, feed) = start();
    first.set_desired_bitrate(1_000_000);
    voice.publish(spec("1", Codec::H264), feed);
    assert_eq!(voice.published().len(), 1);
    assert!(first.wants_keyframe());
    // The server has no room for it yet.
    first.send(6, &[1]);
    assert_eq!(sent(), ["wants 1000000"]);
    let a = info("a", ME, "1");
    // Somebody else's of the same name is not ours.
    voice.offered(String::new(), vec![info("x", UserId(6), "1"), a.clone()]);
    assert!(first.wants_keyframe());
    first.send(7, &[1]);
    assert_eq!(sent(), ["offer", "a H264 at 7"]);
    voice.bandwidth(1_000_000);
    assert_eq!(first.uplink_bps(), Some(1_000_000));
    voice.viewer_limit("x".into(), 1);
    assert_eq!(first.viewer_limit_bps(), None);
    voice.viewer_limit("a".into(), 500_000);
    assert_eq!(first.viewer_limit_bps(), Some(500_000));

    // Another track goes beside it.
    let (second, feed) = start();
    voice.publish(spec("3", Codec::Av1), feed);
    assert_eq!(second.uplink_bps(), Some(1_000_000));
    voice.offered(String::new(), vec![a, info("c", ME, "3")]);
    second.send(1, &[4]);
    first.send(10, &[4]);
    assert_eq!(sent(), ["offer", "c Av1 at 1", "a H264 at 10"]);
    first.wants_keyframe();
    second.wants_keyframe();
    voice.keyframe_requested("c".into());
    assert!(second.wants_keyframe() && !first.wants_keyframe());

    voice.unpublish("1");
    first.send(11, &[4]);
    assert!(first.is_over() && !second.is_over());
    assert_eq!(sent(), ["wants 0"]);
    voice.unpublish("3");
    assert!(voice.published().is_empty());
}

#[test]
fn every_codec_travels_as_itself() {
    let codecs = [Codec::Opus, Codec::H264, Codec::H265, Codec::H266, Codec::Vp8, Codec::Vp9, Codec::Av1];
    for codec in codecs {
        let (peer, mut sent) = unbounded_channel();
        let mut voice = Voice::new(ChannelId(1), ME, peer);
        let (outgoing, feed) = start();
        voice.publish(spec("1", codec), feed);
        voice.offered(String::new(), vec![info("a", ME, "1")]);
        outgoing.send(7, &[1]);
        let sent: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).map(describe).collect();
        assert_eq!(sent.last(), Some(&format!("a {codec:?} at 7")));
    }
}

#[test]
fn a_plugin_gets_the_tracks_it_has_asked_for() {
    let (peer, mut sent) = unbounded_channel();
    let mut voice = Voice::new(ChannelId(1), ME, peer);
    let (tx, actions) = std::sync::mpsc::channel();
    let listener = Listener::new(move |a| drop(tx.send(a)));
    let client = Client::new(listener.events(), "".into(), "".into());
    let receive = |voice: &mut Voice, user, name: &str| {
        let (tx, got) = std::sync::mpsc::channel();
        let incoming = client.stream().receive(user, name, move |r| drop(tx.send(r)));
        let Ok(sleep_plugin::Action::Stream(Action::Receive { user, track, sink })) = actions.recv() else {
            panic!("not asked")
        };
        voice.receive(UserId(user), track, Some(sink));
        (incoming, got)
    };
    let (incoming, got) = receive(&mut voice, 2, "1");
    let (_other, from_other) = receive(&mut voice, 2, "2");
    let tracks = vec![info("a", UserId(1), "1"), info("b", UserId(2), "1"), info("c", UserId(2), "2")];

    voice.offered(String::new(), tracks.clone());
    let frame = |n: u8| EncodedFrame { time: n.into(), data: [n].into() };
    voice.media("a".into(), frame(1), true, true);
    voice.media("b".into(), frame(2), false, true);
    voice.media("c".into(), frame(4), true, true);
    voice.paused(&tracks[0].track, true);
    voice.paused(&tracks[1].track, true);
    incoming.request_keyframe();
    let sent: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).map(describe).collect();
    assert_eq!(sent, ["offer", "keyframe of b"]);
    voice.receive(UserId(2), "1".into(), None);
    voice.media("b".into(), frame(3), true, true);
    let packet =
        |n: u8, contiguous| Received::Packet(Packet { time: n.into(), data: [n].into(), keyframe: true, contiguous });
    let expected = [packet(2, false), Received::Paused(true), Received::Ended];
    assert_eq!(got.try_iter().collect::<Vec<_>>(), expected);
    assert!(incoming.is_over());
    assert_eq!(from_other.try_iter().collect::<Vec<_>>(), [packet(4, true)]);
}
