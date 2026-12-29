//! Real UDP over loopback: production clients (`Peer`) against the SFU.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Duration;

use sleep_media_core::{EncodedFrame, Peer, PeerCommand, PeerEvent, bind_udp_std};
use sleep_media_sfu::{Sfu, SfuEvent};
use sleep_protocol::{ChannelId, TrackInfo, TrackKind, UserId};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(10);

struct Client {
    session: u64,
    tx: UnboundedSender<PeerCommand>,
    rx: UnboundedReceiver<PeerEvent>,
    tracks: Vec<TrackInfo>,
    seen: VecDeque<PeerEvent>,
}

struct Rig {
    sfu: Sfu,
    events: UnboundedReceiver<SfuEvent>,
    addr: SocketAddr,
    clients: Vec<Client>,
}

impl Rig {
    fn new() -> Self {
        let _ =
            tracing_subscriber::fmt().with_env_filter("sleep_media_sfu=debug,str0m=warn").with_test_writer().try_init();
        let socket = bind_udp_std("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap();
        let (sfu, events, engine) = Sfu::new(socket, vec![addr]);
        tokio::spawn(engine);
        Self { sfu, events, addr, clients: vec![] }
    }

    async fn join(&mut self, user: i64, room: i64) -> usize {
        let (peer, offer) = Peer::connect(self.addr).unwrap();
        let session = user as u64;
        let answer = self.sfu.join(session, UserId(user), ChannelId(room), offer).await.unwrap();
        let (tx, command_rx) = unbounded_channel();
        let (event_tx, rx) = unbounded_channel();
        tx.send(PeerCommand::Answer(answer)).unwrap();
        tokio::spawn(peer.run(command_rx, event_tx));
        self.clients.push(Client { session, tx, rx, tracks: vec![], seen: VecDeque::new() });
        let index = self.clients.len() - 1;
        self.until(index, |e| matches!(e, PeerEvent::Connected)).await;
        index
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
            if let SfuEvent::Offer { session, sdp, tracks, .. } = e
                && let Some(c) = self.clients.iter_mut().find(|c| c.session == session)
            {
                c.tracks = tracks;
                let _ = c.tx.send(PeerCommand::Offer(sdp));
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
