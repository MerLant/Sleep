//! What goes to the connection, and what plugins get of it, without a network or devices.

use std::cell::Cell;
use std::time::Duration;

use sleep_client::voice::Voice;
use sleep_media_audio::graph::Graph;
use sleep_media_audio::{AudioEngine, Manual, Settings, add_nodes};
use sleep_media_core::{EncodedFrame, PeerCommand};
use sleep_plugin::Client;
use sleep_plugin::events::Listener;
use sleep_plugin::sound::{Block, CHUNK, Kind, MONO_OR_STEREO};
use sleep_plugin::sound::{Codec as AudioCodec, Exit, Param, Role, Route};
use sleep_plugin::stream::{self, Action, Feed, Needs, Outgoing, Picture, Received};
use sleep_plugin_channel::NODES as BASE;
use sleep_protocol::{ChannelId, Codec, Track, TrackInfo, TrackSpec, UserId};
use tokio::sync::mpsc::unbounded_channel;

const MICROPHONE: &str = "capture";
const SPEAKERS: &str = "listen";
const ROOM: &str = "publish";
const ON_REQUEST: &str = "viewers";

thread_local! {
    /// By the speakers in this tick: left and right.
    static PLAYED: Cell<[[f32; CHUNK]; 2]> = const { Cell::new([[0.0; CHUNK]; 2]) };
}

fn speakers(block: &mut Block<'_>) -> Result<(), String> {
    let sides = PLAYED.get();
    let side = |n: usize, i: usize| sides[n][i] + block.volume * (block.inputs[0][i] + block.inputs[n + 1][i]);
    PLAYED.set(std::array::from_fn(|n| std::array::from_fn(|i| side(n, i))));
    Ok(())
}

const PAD: Kind = Kind {
    name: "Пищалка",
    inputs: &[],
    role: Role::Source(&[Route::Separate(0, true)]),
    ..Kind::mono("pad", |_, _| Err("никак".into()))
};

const NODES: &[Kind] = &[
    PAD,
    Kind { id: MICROPHONE, role: Role::Input(sleep_plugin::sound::Track::Microphone, Route::Send(0)), ..PAD },
    Kind {
        inputs: MONO_OR_STEREO,
        outputs: &[],
        role: Role::Playback,
        ..Kind::mono(SPEAKERS, |_, _| Ok(Box::new(speakers)))
    },
];

const ACCESS: Param = Param { id: ON_REQUEST, ..BASE[2].params[1] };
const TRANSPORT: &[Kind] = &[
    Kind { id: "calls", ..BASE[0] },
    Kind { id: "media", ..BASE[1] },
    Kind {
        id: ROOM,
        params: &[BASE[2].params[0], ACCESS],
        role: Role::Exit(&Exit { codec: AudioCodec::Opus, on_request: Some(ACCESS), media: &[], monitor: None }),
        ..BASE[2]
    },
];

fn direct() -> Graph {
    for (plugin, nodes) in [("test", NODES), ("channel", TRANSPORT)] {
        add_nodes(plugin, nodes, |kind, source| (kind.create)("".as_ref(), source)).unwrap();
    }
    let mut g = Graph::default();
    g.install(&TRANSPORT.iter().collect::<Vec<_>>());
    g.install(&NODES[1..].iter().chain(TRANSPORT).collect::<Vec<_>>());
    assert!(g.reaches(MICROPHONE, ROOM) && g.reaches("media", SPEAKERS));
    g
}
fn engine() -> (AudioEngine, Manual) {
    AudioEngine::manual(Settings { graph: direct(), ..Default::default() }, |_| {})
}

/// The loudest sample of the next 10 ms.
fn play(devices: &mut Manual) -> f32 {
    PLAYED.set([[0.0; CHUNK]; 2]);
    devices.wait(Duration::from_secs(1));
    devices.tick();
    PLAYED.get().iter().flatten().fold(0.0, |loudest, s| loudest.max(s.abs()))
}

/// Both ends of a stream.
fn start() -> (Outgoing, Feed) {
    let (tx, actions) = std::sync::mpsc::channel();
    let listener = Listener::new(move |a| drop(tx.send(a)));
    let client = Client::new(listener.events(), "".into(), "".into());
    let outgoing = client.stream().start(1, stream::Codec::H264, "");
    let Ok(sleep_plugin::Action::Stream(Action::Start { feed, .. })) = actions.recv() else { panic!("no stream") };
    (outgoing, feed)
}

const ME: UserId = UserId(5);

fn spec(name: &str, codec: Codec) -> TrackSpec {
    TrackSpec { group: None, name: name.into(), codec, on_request: true, note: String::new() }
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
fn streams_go_out_until_they_are_stopped() {
    let (peer, mut sent) = unbounded_channel();
    let mut voice = Voice::new(ChannelId(1), ME, peer);
    assert!(voice.set_exits(&direct()));
    let mut sent = || std::iter::from_fn(|| sent.try_recv().ok()).map(describe).collect::<Vec<_>>();
    let (first, feed) = start();
    first.needs(Needs { most: 1_000_000, least: 400_000 });
    voice.stream(spec("1", Codec::H264), feed);
    assert_eq!(voice.published().len(), 2);
    assert!(first.wants_keyframe());
    // The server has no room for it yet.
    first.picture(6, &[1]);
    assert_eq!(sent(), ["wants 1000000"]);
    let a = info("a", ME, "1");
    // Somebody else's of the same name is not ours.
    voice.offered(String::new(), vec![info("x", UserId(6), "1"), a.clone()]);
    assert!(first.wants_keyframe());
    first.picture(7, &[1]);
    assert_eq!(sent(), ["offer", "a H264 at 7"]);
    voice.bandwidth(1_000_000);
    assert_eq!(first.bitrate(), 642_000);
    voice.viewer_limit("x".into(), 1);
    assert_eq!(first.bitrate(), 642_000);
    voice.viewer_limit("a".into(), 500_000);
    assert_eq!(first.bitrate(), 500_000);
    // Not too little, for the sake of the others.
    voice.viewer_limit("a".into(), 100_000);
    assert_eq!(first.bitrate(), 400_000);
    voice.bandwidth(0);
    assert_eq!(first.bitrate(), 0);

    // Another picture goes beside it.
    let (second, feed) = start();
    voice.stream(spec("3", Codec::Av1), feed);
    voice.offered(String::new(), vec![a, info("c", ME, "3")]);
    second.picture(1, &[4]);
    first.picture(10, &[4]);
    assert_eq!(sent(), ["wants 1000000", "offer", "c Av1 at 1", "a H264 at 10"]);
    voice.viewer_limit("a".into(), 9_000_000);
    voice.bandwidth(2_000_000);
    assert_eq!((first.bitrate(), second.bitrate()), (746_000, 746_000));
    first.wants_keyframe();
    second.wants_keyframe();
    voice.keyframe_requested("c".into());
    assert!(second.wants_keyframe() && !first.wants_keyframe());

    voice.stop_streaming("1");
    first.picture(11, &[4]);
    assert!(first.is_over() && !second.is_over());
    assert_eq!((second.bitrate(), sent()), (1_492_000, vec!["wants 0".to_owned()]));
    voice.stop_streaming("3");
    assert_eq!((voice.published().len(), sent()), (1, vec!["wants 0".to_owned()]));
}

#[test]
fn every_codec_travels_as_itself() {
    let codecs = [Codec::H264, Codec::H265, Codec::H266, Codec::Vp8, Codec::Vp9, Codec::Av1];
    for codec in codecs {
        let (peer, mut sent) = unbounded_channel();
        let mut voice = Voice::new(ChannelId(1), ME, peer);
        let (outgoing, feed) = start();
        voice.stream(spec("1", codec), feed);
        voice.offered(String::new(), vec![info("a", ME, "1")]);
        outgoing.picture(7, &[1]);
        let sent: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).map(describe).collect();
        assert_eq!(sent.last(), Some(&format!("a {codec:?} at 7")));
    }
}

#[test]
fn a_plugin_gets_the_streams_it_has_asked_for() {
    let (peer, mut sent) = unbounded_channel();
    let mut voice = Voice::new(ChannelId(1), ME, peer);
    let (tx, actions) = std::sync::mpsc::channel();
    let listener = Listener::new(move |a| drop(tx.send(a)));
    let client = Client::new(listener.events(), "".into(), "".into());
    let receive = |voice: &mut Voice, user, stream: u64| {
        let (tx, got) = std::sync::mpsc::channel();
        let incoming = client.stream().receive(user, stream, move |r| drop(tx.send(r)));
        let Ok(sleep_plugin::Action::Stream(Action::Receive { user, stream, sink })) = actions.recv() else {
            panic!("not asked")
        };
        voice.receive(UserId(user), stream.to_string(), Some(sink));
        (incoming, got)
    };
    let (incoming, got) = receive(&mut voice, 2, 1);
    let (_other, from_other) = receive(&mut voice, 2, 2);
    let tracks = vec![info("a", UserId(1), "1"), info("b", UserId(2), "1"), info("c", UserId(2), "2")];

    // The server makes room only now.
    voice.offered(String::new(), tracks.clone());
    let frame = |n: u8| EncodedFrame { time: n.into(), data: [n].into() };
    voice.picture("a".into(), frame(1), true, true);
    voice.picture("b".into(), frame(2), false, true);
    voice.picture("c".into(), frame(4), true, true);
    voice.paused(&tracks[0].track, true);
    voice.paused(&tracks[1].track, true);
    incoming.request_keyframe();
    let sent: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).map(describe).collect();
    assert_eq!(sent, ["offer", "keyframe of b"]);
    voice.receive(UserId(2), "1".into(), None);
    voice.picture("b".into(), frame(3), true, true);
    let picture =
        |n: u8, contiguous| Received::Picture(Picture { time: n.into(), data: [n].into(), keyframe: true, contiguous });
    let expected = [picture(2, false), Received::Paused(true), Received::Ended];
    assert_eq!(got.try_iter().collect::<Vec<_>>(), expected);
    assert!(incoming.is_over());
    assert_eq!(from_other.try_iter().collect::<Vec<_>>(), [picture(4, true)]);
}

fn set(voice: &Voice, settings: Settings) {
    voice.audio.as_ref().unwrap().apply(settings);
}

#[test]
fn every_exit_is_a_track_for_all_or_for_those_who_watch() {
    let (peer, _sent) = unbounded_channel();
    let mut voice = Voice::new(ChannelId(1), ME, peer);
    let mut graph = direct();
    graph.install(&[&PAD, &TRANSPORT[2]]);
    assert!(voice.set_exits(&graph));
    let all = voice.published();
    assert!(TrackSpec::all_valid(&all));
    let video = |n, group: &str| TrackSpec { group: Some(group.into()), ..spec(n, Codec::H264) };
    assert!(all[1].accompanies(&video("1", "pad")));
    assert!(!all[1].accompanies(&video("2", "other")));
    let all: Vec<_> = all.iter().map(|t| (t.name.as_str(), t.note.as_str(), t.on_request)).collect();
    assert_eq!(all, [(ROOM, "", false), ("publish-2", "Пищалка", true)]);
    // The server hears only of what has changed for it.
    graph.add(SPEAKERS);
    assert!(!voice.set_exits(&graph));
    graph.slot_mut("publish-2").unwrap().values.insert(ON_REQUEST.into(), 0.0);
    assert!(voice.set_exits(&graph) && !voice.published()[1].on_request);
    graph.remove("publish-2");
    assert!(voice.set_exits(&graph));
    assert_eq!(voice.published().len(), 1);
    assert!(voice.set_exits(&Graph::default()) && voice.published().is_empty());
}

#[test]
fn what_leaves_an_exit_travels_on_its_track() {
    let (peer, mut sent) = unbounded_channel();
    let mut voice = Voice::new(ChannelId(1), ME, peer);
    let mut graph = direct();
    graph.add(ROOM);
    voice.set_exits(&graph);
    // The server has no room for it yet.
    voice.send("publish-2", 1, [1].into());
    voice.offered(
        String::new(),
        vec![info("a", ME, ROOM), info("b", ME, "publish-2"), info("c", UserId(6), "publish-3")],
    );
    voice.send(ROOM, 2, [1].into());
    voice.send("publish-2", 2, [1].into());
    voice.send("publish-3", 2, [1].into());
    let sent: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).map(describe).collect();
    assert_eq!(sent, ["offer", "a Opus at 2", "b Opus at 2"]);
}

#[test]
fn exits_of_others_have_volumes_of_their_own() {
    let (peer, _sent) = unbounded_channel();
    let mut voice = Voice::new(ChannelId(1), ME, peer);
    let (engine, mut devices) = engine();
    voice.audio = Some(engine.into());
    let other = UserId(6);
    let named = |mid: &str, name: &str, note: &str| TrackInfo { note: note.into(), ..info(mid, other, name) };
    let both = vec![named("a", ROOM, ""), named("b", "publish-2", "Музыка")];
    voice.offered(String::new(), both.clone());
    let gains = |voice: f32, music: f32| {
        let gains = [((other.0, String::new()), voice), ((other.0, "Музыка".to_owned()), music)].into();
        Settings { graph: direct(), gains, ..Settings::default() }
    };
    let mut time = 0;
    let mut loudest = |voice: &Voice, mid: &str| {
        let mut encoder = opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::Voip).unwrap();
        let mut loudest = 0.0f32;
        for _ in 0..25 {
            let tone: Vec<f32> = (0..960).map(|n| if n / 50 % 2 == 0 { 0.3 } else { -0.3 }).collect();
            let data = encoder.encode_vec_float(&tone, 1275).unwrap().into();
            voice.sound(mid.into(), EncodedFrame { time, data });
            time += 960;
            loudest = (0..2).map(|_| play(&mut devices)).fold(loudest, f32::max);
        }
        // What is left of it.
        (0..50).for_each(|_| _ = play(&mut devices));
        loudest
    };
    set(&voice, gains(0.0, 1.0));
    assert!(loudest(&voice, "a") == 0.0 && loudest(&voice, "b") > 0.1);
    set(&voice, gains(1.0, 0.0));
    assert!(loudest(&voice, "a") > 0.1 && loudest(&voice, "b") == 0.0);
    // One of them is gone.
    voice.offered(String::new(), both[1..].to_vec());
    assert_eq!(loudest(&voice, "a"), 0.0);
}
