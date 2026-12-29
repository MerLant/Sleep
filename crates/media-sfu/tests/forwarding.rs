//! Real UDP over loopback: production clients (`Peer`) against the SFU.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sleep_media_core::{EncodedFrame, Peer, PeerCommand, PeerEvent, bind_udp_std};
use sleep_media_sfu::{Sfu, SfuEvent};
use sleep_protocol::{ChannelId, TrackInfo, TrackKind, UserId};
use tokio::net::UdpSocket;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(10);

struct Client {
    session: u64,
    tx: UnboundedSender<PeerCommand>,
    rx: UnboundedReceiver<PeerEvent>,
    tracks: Vec<TrackInfo>,
    seen: VecDeque<PeerEvent>,
    /// What the server is reached at.
    addr: SocketAddr,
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
    pauses: Vec<(UserId, bool)>,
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
        let (peer, offer) = Peer::connect(addr).unwrap();
        let session = user as u64;
        let answer = self.sfu.join(session, UserId(user), ChannelId(room), offer).await.unwrap();
        let (tx, command_rx) = unbounded_channel();
        let (event_tx, rx) = unbounded_channel();
        tx.send(PeerCommand::Answer(self.route(answer, addr))).unwrap();
        tokio::spawn(peer.run(command_rx, event_tx));
        self.clients.push(Client { session, tx, rx, tracks: vec![], seen: VecDeque::new(), addr });
        let index = self.clients.len() - 1;
        self.until(index, |e| matches!(e, PeerEvent::Connected)).await;
        index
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
                SfuEvent::Paused { user, paused, .. } => self.pauses.push((user, paused)),
                SfuEvent::Closed { .. } => {}
            }
        }
        for c in &mut self.clients {
            while let Ok(e) = c.rx.try_recv() {
                match e {
                    PeerEvent::Answer(sdp) => self.sfu.answer(c.session, sdp),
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

fn voice(i: u64) -> PeerCommand {
    PeerCommand::Audio(EncodedFrame { time: i * 960, data: vec![0xfc, i as u8, 1, 2, 3].into() })
}

/// Annex B access unit; `idr` adds parameter sets like a real encoder does.
fn picture(i: u64, idr: bool, size: usize) -> PeerCommand {
    let mut data = vec![];
    if idr {
        data.extend([0, 0, 0, 1, 0x67, 0x64, 0x0c, 0x34, 0xac, 0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80]);
    }
    data.extend([0, 0, 0, 1, if idr { 0x65 } else { 0x41 }]);
    data.extend((0..size).map(|n| (n % 251) as u8 | 0x04));
    PeerCommand::Video(EncodedFrame { time: i * 1500, data: data.into() })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn voice_reaches_the_room_and_only_the_room() {
    let mut rig = Rig::new();
    let a = rig.join(1, 10).await;
    let b = rig.join(2, 10).await;
    let c = rig.join(3, 99).await;
    rig.settle().await;
    rig.drain(c);

    let tx = rig.clients[a].tx.clone();
    tokio::spawn(async move {
        for i in 0..200 {
            let _ = tx.send(voice(i));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let got = rig.until(b, |e| matches!(e, PeerEvent::Media { video: false, .. })).await;
    let PeerEvent::Media { mid, frame, .. } = got else { unreachable!() };
    assert_eq!(&frame.data[2..], &[1, 2, 3]);
    let track = rig.clients[b].tracks.iter().find(|t| t.mid == mid).expect("mid is mapped");
    assert_eq!((track.user_id, track.kind), (UserId(1), TrackKind::Voice));

    rig.settle().await;
    assert_eq!(rig.drain(c), 0, "media leaked into another room");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn screen_is_opt_in_and_starts_with_a_keyframe() {
    let mut rig = Rig::new();
    let a = rig.join(1, 10).await;
    let b = rig.join(2, 10).await;
    rig.settle().await;

    // Not watching: nothing may arrive, even keyframes.
    for i in 0..20 {
        rig.clients[a].tx.send(picture(i, i == 0, 5_000)).unwrap();
        rig.relay();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(rig.drain(b), 0);
    rig.drain(a);

    // Watching asks the sender for a keyframe...
    rig.sfu.watch(2, Some(UserId(1)));
    rig.until(a, |e| matches!(e, PeerEvent::KeyframeRequested)).await;
    // ...and a delta frame before it is withheld. 1 MB is a 4K-sized keyframe.
    rig.clients[a].tx.send(picture(30, false, 5_000)).unwrap();
    rig.clients[a].tx.send(picture(31, true, 1_000_000)).unwrap();
    rig.clients[a].tx.send(picture(32, false, 5_000)).unwrap();
    let PeerEvent::Media { keyframe, frame, .. } =
        rig.until(b, |e| matches!(e, PeerEvent::Media { video: true, .. })).await
    else {
        unreachable!()
    };
    assert!(keyframe);
    assert!(frame.data.len() > 1_000_000, "keyframe truncated: {}", frame.data.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sound_of_a_screen_reaches_only_who_watches_it() {
    let mut rig = Rig::new();
    let a = rig.join(1, 10).await;
    let b = rig.join(2, 10).await;
    rig.settle().await;
    let send = |rig: &Rig, range: std::ops::Range<u64>| {
        for i in range {
            let data = vec![0xfc, i as u8, 7, 7, 7].into();
            rig.clients[a].tx.send(PeerCommand::ScreenSound(EncodedFrame { time: i * 960, data })).unwrap();
            // The voice and a clip go on beside it.
            rig.clients[a].tx.send(voice(i)).unwrap();
            let data = vec![0xfc, i as u8, 9, 9, 9].into();
            rig.clients[a].tx.send(PeerCommand::Sounds(EncodedFrame { time: i * 960, data })).unwrap();
        }
    };
    // Which kinds of tracks have brought something.
    let heard = |rig: &mut Rig| {
        rig.relay();
        let Client { seen, tracks, .. } = &mut rig.clients[b];
        let mut kinds = vec![];
        for event in seen.drain(..) {
            let PeerEvent::Media { mid, frame, .. } = event else { continue };
            let kind = tracks.iter().find(|t| t.mid == mid).expect("mid is mapped").kind;
            let sent = match kind {
                TrackKind::Voice => [1, 2, 3],
                TrackKind::ScreenSound => [7; 3],
                TrackKind::Sounds => [9; 3],
                TrackKind::Screen => unreachable!(),
            };
            assert_eq!(frame.data[2..], sent);
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        kinds.sort_by_key(|k| *k as u8);
        kinds
    };
    send(&rig, 0..10);
    rig.settle().await;
    assert_eq!(heard(&mut rig), [TrackKind::Voice, TrackKind::Sounds]);

    rig.sfu.watch(2, Some(UserId(1)));
    rig.settle().await;
    send(&rig, 10..20);
    rig.settle().await;
    assert_eq!(heard(&mut rig), [TrackKind::Voice, TrackKind::ScreenSound, TrackKind::Sounds]);

    rig.sfu.watch(2, None);
    rig.settle().await;
    send(&rig, 20..30);
    rig.settle().await;
    assert_eq!(heard(&mut rig), [TrackKind::Voice, TrackKind::Sounds]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leaving_removes_tracks_and_rejoining_restores_them() {
    let mut rig = Rig::new();
    let a = rig.join(1, 10).await;
    let b = rig.join(2, 10).await;
    rig.settle().await;
    assert_eq!(rig.clients[b].tracks.len(), 4);

    rig.sfu.leave(1);
    rig.settle().await;
    assert!(rig.clients[b].tracks.is_empty());

    rig.clients.remove(a);
    let a = rig.join(4, 10).await;
    rig.settle().await;
    let b = 0;
    assert!(rig.clients[b].tracks.iter().all(|t| t.user_id == UserId(4)));
    assert_eq!(rig.clients[b].tracks.len(), 4);
    let tx = rig.clients[a].tx.clone();
    tokio::spawn(async move {
        for i in 0..200 {
            let _ = tx.send(voice(i));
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
    rig.clients[sharer].tx.send(PeerCommand::DesiredScreenBitrate(most)).unwrap();
    let mut seconds_seen: Vec<Second> = vec![];
    let mut key = false;
    while seconds_seen.len() < steady || !seconds_seen[seconds_seen.len() - steady..].iter().all(&good) {
        assert!(start.elapsed() < Duration::from_secs(longest), "it does not become as it should be");
        let mut got = vec![0; viewers.len() * 2];
        for _ in 0..30 {
            rig.relay();
            for e in rig.clients[sharer].seen.drain(..) {
                match e {
                    PeerEvent::ViewerLimit(to) => viewers_take = to.clamp(least, most),
                    PeerEvent::Bandwidth(to) => rig.uplink = to * 85 / 100,
                    PeerEvent::KeyframeRequested => key = true,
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
            let PeerCommand::Video(picture) = picture(0, key, size as usize * if key { 3 } else { 1 }) else {
                unreachable!()
            };
            key = false;
            let tx = &rig.clients[sharer].tx;
            tx.send(PeerCommand::Video(EncodedFrame { time: frame * 3000, ..picture })).unwrap();
            let sound = vec![0xfc; 300].into();
            tx.send(PeerCommand::ScreenSound(EncodedFrame { time: frame * 1600, data: sound })).unwrap();
            frame += 1;
            tokio::time::sleep(Duration::from_micros(32_000)).await;
        }
        println!(
            "{:>3} s: limit {:>5} kbit/s, pictures and sounds {got:?}, {:?}",
            start.elapsed().as_secs(),
            limit / 1000,
            rig.pauses
        );
        let paused = rig.pauses.last().is_some_and(|(_, paused)| *paused);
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
    rig.settle().await;
    rig.sfu.watch(2, Some(UserId(1)));
    rig.sfu.watch(3, Some(UserId(1)));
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
    assert_eq!(rig.pauses, [(UserId(3), true)]);
    // The connection becomes better, though not good enough for what the other one gets.
    rate.store(4_000_000, Ordering::Relaxed);
    // Long enough to see that it is not paused again.
    let goes_on = |s: &Second| !s.paused && s.got[2] >= 20 && s.limit < 4_000_000;
    share(&mut rig, sharer, &viewers, BITS, (10, 60), goes_on).await;
    assert_eq!(rig.pauses, [(UserId(3), true), (UserId(3), false)]);
}
