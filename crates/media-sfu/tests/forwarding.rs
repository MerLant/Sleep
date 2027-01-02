//! Real UDP over loopback: production clients (`Peer`) against the SFU.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sleep_media_core::{Codec as Rtc, EncodedFrame, Mid, Peer, PeerCommand, PeerEvent, bind_udp_std};
use sleep_media_sfu::{Sfu, SfuEvent};
use sleep_protocol::{ChannelId, Codec, Track, TrackInfo, TrackSpec, UserId};
use tokio::net::UdpSocket;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(10);

struct Client {
    session: u64,
    tx: UnboundedSender<PeerCommand>,
    rx: UnboundedReceiver<PeerEvent>,
    voice: Mid,
    tracks: Vec<TrackInfo>,
    seen: VecDeque<PeerEvent>,
    /// What the server is reached at.
    addr: SocketAddr,
}

impl Client {
    fn track(&self, user: i64, name: &str, kind: TrackKind) -> Option<Mid> {
        let track = track_of(user, name, kind);
        self.tracks.iter().find(|t| t.track == track).map(|t| t.mid.as_str().into())
    }

    /// On a track of its own, which the server has to have made room for.
    fn send(&self, name: &str, kind: TrackKind, frame: EncodedFrame) {
        let mid = self.track(self.session as i64, name, kind).expect("there is room for it");
        let codec = if kind == TrackKind::Video { Rtc::H264 } else { Rtc::Opus };
        self.tx.send(PeerCommand::Send(mid, codec, frame)).unwrap();
    }

    fn picture(&self, frame: EncodedFrame) {
        self.send("screen", TrackKind::Video, frame);
    }
}

/// What somebody shows comes with a sound of its own.
#[derive(Clone, Copy, PartialEq)]
enum TrackKind {
    Audio,
    Video,
}

fn track_of(user: i64, name: &str, kind: TrackKind) -> Track {
    let is_sound = kind == TrackKind::Audio && name != VOICE;
    Track { user_id: UserId(user), name: if is_sound { format!("{name} sound") } else { name.into() } }
}

/// What a client sends: its voice, and these streams.
const VOICE: &str = "voice";

fn sends(streams: &[&str]) -> Vec<TrackSpec> {
    let spec = |name: &str, codec, on_request| TrackSpec {
        group: None,
        name: name.into(),
        codec,
        on_request,
        note: name.to_uppercase(),
    };
    let both = [(Codec::H264, TrackKind::Video), (Codec::Opus, TrackKind::Audio)];
    let streams = streams.iter().flat_map(|n| both.map(|(codec, kind)| spec(&track_of(1, n, kind).name, codec, true)));
    [spec(VOICE, Codec::Opus, false)].into_iter().chain(streams).collect()
}

/// Both halves of these streams of user 1.
fn wants(streams: &[&str]) -> Vec<Track> {
    streams.iter().flat_map(|n| [TrackKind::Video, TrackKind::Audio].map(|kind| track_of(1, n, kind))).collect()
}

const DISTANCE: Duration = Duration::from_millis(15);

/// A connection to `server` that takes only so many bits per second towards the client. The
/// rest waits for up to 300 ms, and is lost beyond that. Every way takes [`DISTANCE`].
async fn slow_link(server: SocketAddr, rate: Arc<AtomicU64>) -> SocketAddr {
    let near = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let far = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = near.local_addr().unwrap();
    // Delivers in order, not before the time.
    let deliver = |socket: Arc<UdpSocket>| {
        let (queue, mut queued) = unbounded_channel::<(Instant, SocketAddr, Vec<u8>)>();
        tokio::spawn(async move {
            while let Some((at, to, data)) = queued.recv().await {
                tokio::time::sleep_until((at + DISTANCE).into()).await;
                let _ = socket.send_to(&data, to).await;
            }
        });
        queue
    };
    let (to_client, to_server) = (deliver(near.clone()), deliver(far.clone()));
    tokio::spawn(async move {
        let (mut up, mut down) = ([0; 2048], [0; 2048]);
        let (mut client, mut free) = (None, Instant::now());
        loop {
            tokio::select! {
                Ok((n, from)) = near.recv_from(&mut up) => {
                    client = Some(from);
                    let _ = to_server.send((Instant::now(), server, up[..n].to_vec()));
                }
                Ok((n, _)) = far.recv_from(&mut down) => {
                    let now = Instant::now();
                    free = free.max(now);
                    let Some(client) = client.filter(|_| free - now < Duration::from_millis(300)) else { continue };
                    free += Duration::from_secs_f64(n as f64 * 8.0 / rate.load(Ordering::Relaxed) as f64);
                    let _ = to_client.send((free, client, down[..n].to_vec()));
                }
            }
        }
    });
    addr
}

struct Rig {
    sfu: Sfu,
    events: UnboundedReceiver<SfuEvent>,
    addr: SocketAddr,
    clients: Vec<Client>,
    pauses: Vec<(UserId, String, bool)>,
    /// How many pictures have been shared.
    frame: u64,
    /// What the sharer may send, as far as its own connection is concerned.
    uplink: u64,
}

impl Rig {
    fn new() -> Self {
        let _ =
            tracing_subscriber::fmt().with_env_filter("sleep_media_sfu=debug,str0m=warn").with_test_writer().try_init();
        let socket = bind_udp_std("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap();
        let (sfu, events, engine) = Sfu::new(socket, vec![addr]);
        tokio::spawn(engine);
        Self { sfu, events, addr, clients: vec![], pauses: vec![], frame: 0, uplink: 1_500_000 }
    }

    async fn join(&mut self, user: i64, room: i64) -> usize {
        self.join_over(self.addr, user, room).await
    }

    async fn join_over(&mut self, addr: SocketAddr, user: i64, room: i64) -> usize {
        let (peer, offer, voice) = Peer::connect(addr).unwrap();
        let tracks = [(voice.to_string(), sends(&[]).remove(0))].into();
        let session = user as u64;
        let answer = self.sfu.join(session, UserId(user), ChannelId(room), offer, tracks).await.unwrap();
        let (tx, command_rx) = unbounded_channel();
        let (event_tx, rx) = unbounded_channel();
        tx.send(PeerCommand::Answer(self.route(answer, addr))).unwrap();
        tokio::spawn(peer.run(command_rx, event_tx));
        self.clients.push(Client { session, tx, rx, voice, tracks: vec![], seen: VecDeque::new(), addr });
        let index = self.clients.len() - 1;
        self.until(index, |e| matches!(e, PeerEvent::Connected)).await;
        index
    }

    async fn publish(&mut self, client: usize, streams: &[&str]) {
        self.sfu.publish(self.clients[client].session, sends(streams));
        self.settle().await;
    }

    /// The same candidates, but over another address.
    fn route(&self, sdp: String, addr: SocketAddr) -> String {
        let place = |a: SocketAddr| format!("{} {} typ", a.ip(), a.port());
        sdp.replace(&place(self.addr), &place(addr))
    }

    /// Relays signalling until `client` sees a matching event.
    async fn until(&mut self, client: usize, mut found: impl FnMut(&PeerEvent) -> bool) -> PeerEvent {
        timeout(LIMIT, async {
            loop {
                self.relay();
                while let Some(e) = self.clients[client].seen.pop_front() {
                    if found(&e) {
                        return e;
                    }
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("timed out waiting for a peer event")
    }

    fn relay(&mut self) {
        while let Ok(e) = self.events.try_recv() {
            match e {
                SfuEvent::Offer { session, sdp, tracks, .. } => {
                    let Some(i) = self.clients.iter().position(|c| c.session == session) else { continue };
                    let sdp = self.route(sdp, self.clients[i].addr);
                    self.clients[i].tracks = tracks;
                    let _ = self.clients[i].tx.send(PeerCommand::Offer(sdp));
                }
                SfuEvent::Paused { user, track, paused, .. } => self.pauses.push((user, track.name, paused)),
                SfuEvent::Closed { .. } => {}
            }
        }
        for c in &mut self.clients {
            while let Ok(e) = c.rx.try_recv() {
                match e {
                    PeerEvent::Answer(sdp) => self.sfu.answer(c.session, sdp),
                    PeerEvent::Closed(reason) => println!("client {} closed: {reason}", c.session),
                    e => c.seen.push_back(e),
                }
            }
        }
    }

    async fn settle(&mut self) {
        for _ in 0..150 {
            self.relay();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// Discards everything received so far; returns how much of it was media.
    fn drain(&mut self, client: usize) -> usize {
        self.relay();
        let seen = std::mem::take(&mut self.clients[client].seen);
        seen.iter().filter(|e| matches!(e, PeerEvent::Media { .. })).count()
    }
}

fn sound(i: u64, content: u8) -> EncodedFrame {
    EncodedFrame { time: i * 960, data: vec![0xfc, i as u8, content, 2, 3].into() }
}

/// Annex B access unit; `idr` adds parameter sets like a real encoder does.
fn picture(i: u64, idr: bool, size: usize) -> EncodedFrame {
    let mut data = vec![];
    if idr {
        data.extend([0, 0, 0, 1, 0x67, 0x64, 0x0c, 0x34, 0xac, 0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80]);
    }
    data.extend([0, 0, 0, 1, if idr { 0x65 } else { 0x41 }]);
    data.extend((0..size).map(|n| (n % 251) as u8 | 0x04));
    EncodedFrame { time: i * 1500, data: data.into() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn voice_reaches_the_room_and_only_the_room() {
    let mut rig = Rig::new();
    let a = rig.join(1, 10).await;
    let b = rig.join(2, 10).await;
    let c = rig.join(3, 99).await;
    rig.settle().await;
    rig.drain(c);

    let (tx, mid) = (rig.clients[a].tx.clone(), rig.clients[a].voice);
    tokio::spawn(async move {
        for i in 0..200 {
            let _ = tx.send(PeerCommand::Send(mid, Rtc::Opus, sound(i, 1)));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let got = rig.until(b, |e| matches!(e, PeerEvent::Media { video: false, .. })).await;
    let PeerEvent::Media { mid, frame, .. } = got else { unreachable!() };
    assert_eq!(&frame.data[2..], &[1, 2, 3]);
    assert_eq!(rig.clients[b].track(1, VOICE, TrackKind::Audio), Some(mid));
    assert!(rig.clients[b].tracks.iter().all(|t| t.note == t.track.name.to_uppercase()));

    rig.settle().await;
    assert_eq!(rig.drain(c), 0, "media leaked into another room");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn video_is_opt_in_and_starts_with_a_keyframe() {
    let mut rig = Rig::new();
    let a = rig.join(1, 10).await;
    let b = rig.join(2, 10).await;
    rig.publish(a, &["screen"]).await;

    // Not watching: nothing may arrive, even keyframes.
    for i in 0..20 {
        rig.clients[a].picture(picture(i, i == 0, 5_000));
        rig.relay();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(rig.drain(b), 0);
    rig.drain(a);
    // Nor is there anything to negotiate before somebody wants it.
    assert_eq!(rig.clients[b].track(1, "screen", TrackKind::Video), None);

    // Watching asks the sender for a keyframe...
    rig.sfu.subscribe(2, wants(&["screen"]));
    let mid = rig.clients[a].track(1, "screen", TrackKind::Video).unwrap();
    rig.until(a, |e| matches!(e, PeerEvent::KeyframeRequested(of) if *of == mid)).await;
    // ...and a delta frame before it is withheld. 1 MB is a 4K-sized keyframe.
    rig.clients[a].picture(picture(30, false, 5_000));
    rig.clients[a].picture(picture(31, true, 1_000_000));
    rig.clients[a].picture(picture(32, false, 5_000));
    let PeerEvent::Media { keyframe, frame, .. } =
        rig.until(b, |e| matches!(e, PeerEvent::Media { video: true, .. })).await
    else {
        unreachable!()
    };
    assert!(keyframe);
    assert!(frame.data.len() > 1_000_000, "keyframe truncated: {}", frame.data.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn everybody_gets_what_they_have_subscribed_to() {
    let mut rig = Rig::new();
    let a = rig.join(1, 10).await;
    let b = rig.join(2, 10).await;
    rig.publish(a, &["screen", "camera"]).await;
    let send = |rig: &Rig, range: std::ops::Range<u64>| {
        for i in range {
            let client = &rig.clients[a];
            client.send(VOICE, TrackKind::Audio, sound(i, 1));
            for (name, content) in [("screen", 7), ("camera", 9)] {
                if client.track(1, name, TrackKind::Audio).is_some() {
                    client.send(name, TrackKind::Audio, sound(i, content));
                    client.send(name, TrackKind::Video, picture(i, true, 500 + usize::from(content)));
                }
            }
        }
    };
    // What has brought something.
    let got = |rig: &mut Rig| {
        rig.relay();
        let Client { seen, tracks, .. } = &mut rig.clients[b];
        let mut got = std::collections::BTreeSet::new();
        for event in seen.drain(..) {
            let PeerEvent::Media { mid, frame, video, .. } = event else { continue };
            let track = &tracks.iter().find(|t| Mid::from(t.mid.as_str()) == mid).expect("mid is mapped").track;
            let content = if video { (frame.data.len() - 522) as u8 } else { frame.data[2] };
            let expected = if track.name == VOICE {
                1
            } else if track.name.starts_with("screen") {
                7
            } else {
                9
            };
            assert_eq!((content, video), (expected, ["screen", "camera"].contains(&track.name.as_str())));
            got.insert(track.name.clone());
        }
        got.into_iter().collect::<Vec<_>>()
    };
    let mut at = 0;
    let mut round = async |rig: &mut Rig| {
        rig.settle().await;
        got(rig);
        send(rig, at..at + 10);
        at += 10;
        rig.settle().await;
        got(rig)
    };
    assert_eq!(round(&mut rig).await, ["voice"]);
    rig.sfu.subscribe(2, wants(&["screen"]));
    assert_eq!(round(&mut rig).await, ["screen", "screen sound", "voice"]);
    // Both at once, or only a part.
    rig.sfu.subscribe(2, wants(&["screen", "camera", "nothing"]));
    let all = ["camera", "camera sound", "screen", "screen sound", "voice"];
    assert_eq!(round(&mut rig).await, all);
    rig.sfu.subscribe(2, vec![track_of(1, "camera", TrackKind::Audio)]);
    assert_eq!(round(&mut rig).await, ["camera sound", "voice"]);

    // What was withdrawn is not wanted any more when it comes back.
    rig.sfu.subscribe(2, wants(&["screen", "camera"]));
    rig.publish(a, &["camera"]).await;
    assert_eq!(round(&mut rig).await, ["camera", "camera sound", "voice"]);
    rig.publish(a, &["camera", "screen"]).await;
    assert_eq!(round(&mut rig).await, ["camera", "camera sound", "voice"]);
    rig.sfu.subscribe(2, wants(&["screen"]));
    assert_eq!(round(&mut rig).await, ["screen", "screen sound", "voice"]);
    // Without waiting for the server in between.
    rig.sfu.publish(1, sends(&[]));
    rig.sfu.publish(1, sends(&["screen"]));
    rig.sfu.subscribe(2, wants(&["screen"]));
    assert_eq!(round(&mut rig).await, ["screen", "screen sound", "voice"]);
    rig.sfu.subscribe(2, vec![]);
    assert_eq!(round(&mut rig).await, ["voice"]);
}

/// The least that every codec takes for a keyframe and for one that is none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_codec_finds_its_way() {
    const ANNEX_B: [u8; 4] = [0, 0, 0, 1];
    let units = |units: &[&[u8]]| units.iter().flat_map(|u| [&ANNEX_B, *u].concat()).collect::<Vec<u8>>();
    let body = [0x55; 40];
    let with = |head: &[u8]| [head, &body].concat();
    // Of AV1, with its size.
    let obu = |head: u8| [&[head, 40], &body[..]].concat();
    let codecs = [
        (
            Codec::H265,
            Rtc::H265,
            units(&[&with(&[0x40, 1]), &with(&[0x42, 1]), &with(&[0x44, 1]), &with(&[0x26, 1])]),
            units(&[&with(&[0x02, 1])]),
        ),
        (
            Codec::H266,
            Rtc::H266,
            units(&[&with(&[0, 0x79]), &with(&[0, 0x81]), &with(&[0, 0x39])]),
            units(&[&with(&[0, 0x01])]),
        ),
        (Codec::Vp8, Rtc::Vp8, with(&[0x10, 2, 0, 0x9d, 1, 0x2a, 64, 0, 64, 0]), with(&[0x11, 2, 0])),
        (Codec::Vp9, Rtc::Vp9, with(&[0x82, 0x49, 0x83, 0x42, 0x20, 3, 0xf0, 3, 0xf0]), with(&[0x86, 0])),
        (Codec::Av1, Rtc::Av1, [obu(0x0a), obu(0x32)].concat(), obu(0x32)),
    ];
    let mut rig = Rig::new();
    let a = rig.join(1, 10).await;
    let b = rig.join(2, 10).await;
    let spec = |(codec, ..): &(Codec, _, _, _)| TrackSpec {
        group: None,
        name: format!("{codec:?}"),
        codec: *codec,
        on_request: true,
        note: String::new(),
    };
    rig.sfu.publish(1, codecs.iter().map(spec).collect());
    rig.settle().await;
    for (codec, rtc, keyframe, other) in codecs {
        let name = format!("{codec:?}");
        rig.sfu.subscribe(2, vec![track_of(1, &name, TrackKind::Video)]);
        rig.settle().await;
        rig.drain(b);
        let mid = rig.clients[a].track(1, &name, TrackKind::Video).unwrap();
        let send = |rig: &Rig, time, data: &[u8]| {
            rig.clients[a].tx.send(PeerCommand::Send(mid, rtc, EncodedFrame { time, data: data.into() })).unwrap();
        };
        // The first one is of no use.
        for (time, data) in [(0, &other), (3000, &keyframe), (6000, &other)] {
            send(&rig, time, data);
        }
        for expected in [true, false] {
            let got = rig.until(b, |e| matches!(e, PeerEvent::Media { .. })).await;
            let PeerEvent::Media { keyframe, video, frame, mid, .. } = got else { unreachable!() };
            assert_eq!((keyframe, video), (expected, true), "{name}");
            assert!(frame.data.ends_with(&body), "{name}: {:?}", frame.data);
            assert_eq!(rig.clients[b].track(1, &name, TrackKind::Video), Some(mid));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leaving_removes_tracks_and_rejoining_restores_them() {
    let mut rig = Rig::new();
    let a = rig.join(1, 10).await;
    let b = rig.join(2, 10).await;
    rig.settle().await;
    // Our own voice, and that of the other one.
    assert_eq!(rig.clients[b].tracks.len(), 2);

    rig.sfu.leave(1);
    rig.settle().await;
    assert_eq!(rig.clients[b].tracks.len(), 1);

    rig.clients.remove(a);
    let a = rig.join(4, 10).await;
    rig.settle().await;
    let b = 0;
    assert!(rig.clients[b].track(4, VOICE, TrackKind::Audio).is_some());
    assert_eq!(rig.clients[b].tracks.len(), 2);
    let (tx, mid) = (rig.clients[a].tx.clone(), rig.clients[a].voice);
    tokio::spawn(async move {
        for i in 0..200 {
            let _ = tx.send(PeerCommand::Send(mid, Rtc::Opus, sound(i, 1)));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    rig.until(b, |e| matches!(e, PeerEvent::Media { video: false, .. })).await;
}

struct Second {
    /// What the sharer sends at the end of it, bits per second.
    limit: u64,
    /// Pictures and sounds that have reached each viewer.
    got: Vec<usize>,
    /// Somebody gets no picture.
    paused: bool,
}

/// Shares a screen like the client does: as many bits as the viewers take, but at least
/// `least` and at most `most`. Ends once the last `steady` seconds are all as they should be,
/// and fails if that takes longer than `longest`. Prints what happens every second.
async fn share(
    rig: &mut Rig,
    sharer: usize,
    viewers: &[usize],
    bits: (u64, u64),
    (steady, longest): (usize, u64),
    good: impl Fn(&Second) -> bool,
) -> Vec<Second> {
    let (least, most) = bits;
    let start = Instant::now();
    // Like the client: what its own connection takes at first, then what is estimated.
    let (mut limit, mut viewers_take) = (1_500_000, most);
    let mut frame = rig.frame;
    rig.clients[sharer].tx.send(PeerCommand::DesiredBitrate(most)).unwrap();
    let mut seconds_seen: Vec<Second> = vec![];
    let mut key = false;
    while seconds_seen.len() < steady || !seconds_seen[seconds_seen.len() - steady..].iter().all(&good) {
        assert!(start.elapsed() < Duration::from_secs(longest), "it does not become as it should be");
        let mut got = vec![0; viewers.len() * 2];
        for _ in 0..30 {
            rig.relay();
            for e in rig.clients[sharer].seen.drain(..) {
                match e {
                    PeerEvent::ViewerLimit(_, to) => viewers_take = to.clamp(least, most),
                    PeerEvent::Bandwidth(to) => rig.uplink = to * 85 / 100,
                    PeerEvent::KeyframeRequested(_) => key = true,
                    _ => {}
                }
            }
            for (i, viewer) in viewers.iter().enumerate() {
                for e in rig.clients[*viewer].seen.drain(..) {
                    if let PeerEvent::Media { video, .. } = e {
                        got[i * 2 + usize::from(!video)] += 1;
                    }
                }
            }
            limit = viewers_take.min(rig.uplink);
            let size = limit / 8 / 30;
            let picture = picture(0, key, size as usize * if key { 3 } else { 1 });
            key = false;
            let client = &rig.clients[sharer];
            client.picture(EncodedFrame { time: frame * 3000, ..picture });
            let sound = vec![0xfc; 300].into();
            client.send("screen", TrackKind::Audio, EncodedFrame { time: frame * 1600, data: sound });
            frame += 1;
            tokio::time::sleep(Duration::from_micros(32_000)).await;
        }
        println!(
            "{:>3} s: limit {:>5} kbit/s, pictures and sounds {got:?}, {:?}",
            start.elapsed().as_secs(),
            limit / 1000,
            rig.pauses
        );
        let paused = rig.pauses.last().is_some_and(|(.., paused)| *paused);
        seconds_seen.push(Second { limit, got, paused });
    }
    rig.frame = frame;
    seconds_seen
}

/// Somebody shares a screen; one viewer has a fast connection, and the other one takes only so
/// many bits per second. Returns the two viewers with the sharer first.
async fn watched_by_two(slow: &Arc<AtomicU64>) -> (Rig, usize, [usize; 2]) {
    let mut rig = Rig::new();
    let sharer = rig.join(1, 10).await;
    let fast = rig.join(2, 10).await;
    let link = slow_link(rig.addr, slow.clone()).await;
    let slow = rig.join_over(link, 3, 10).await;
    rig.publish(sharer, &["screen"]).await;
    rig.sfu.subscribe(2, wants(&["screen"]));
    rig.sfu.subscribe(3, wants(&["screen"]));
    (rig, sharer, [fast, slow])
}

/// What 1080p60 asks for, and the least it goes down to for viewers.
const BITS: (u64, u64) = (1_900_000, 7_500_000);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_bitrate_follows_the_slowest_viewer() {
    let (mut rig, sharer, viewers) = watched_by_two(&Arc::new(AtomicU64::new(4_000_000))).await;
    // A second is about 30 pictures.
    let fits = |s: &Second| (BITS.0..4_000_000).contains(&s.limit) && s.got[2] >= 20;
    let seen = share(&mut rig, sharer, &viewers, BITS, (10, 45), fits).await;
    assert!(seen[1..].iter().all(|s| s.got[0] >= 20), "the fast viewer has to wait");
    assert_eq!(rig.pauses, []);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_is_too_slow_gets_only_the_sound_for_a_while() {
    let rate = Arc::new(AtomicU64::new(1_000_000));
    let (mut rig, sharer, viewers) = watched_by_two(&rate).await;
    // Only the sound, though probes repeat old packets, which may complete an old picture. The
    // other one gets nearly all there is, so the way back is the longest.
    let sound = |s: &Second| s.paused && s.got[2] <= 2 && s.got[3] >= 20 && s.got[0] >= 25 && s.limit > 7_000_000;
    share(&mut rig, sharer, &viewers, BITS, (3, 40), sound).await;
    assert_eq!(rig.pauses, [(UserId(3), "screen".into(), true)]);
    // The connection becomes better, though not good enough for what the other one gets.
    rate.store(4_000_000, Ordering::Relaxed);
    // Long enough to see that it is not paused again.
    let goes_on = |s: &Second| !s.paused && s.got[2] >= 20 && s.limit < 4_000_000;
    share(&mut rig, sharer, &viewers, BITS, (10, 60), goes_on).await;
    assert_eq!(rig.pauses, [(UserId(3), "screen".into(), true), (UserId(3), "screen".into(), false)]);
}
