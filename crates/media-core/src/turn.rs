//! TURN over TCP, for networks that let no UDP through. Both ends are here:
//! the client's [`Relay`], and [`serve`], which relays to our own SFU only.

mod client;
mod server;

use std::time::{Duration, Instant};

pub use client::{Incoming, Relay};
pub use server::{Ticket, Users, serve};
use turn_server_proto::types::Instant as TurnInstant;

const REALM: &str = "sleep";
/// Bytes waiting for a slow connection: a 4K keyframe has to fit. Beyond that packets are dropped, which
/// tells the sender's bandwidth estimation to slow down.
const BACKLOG: usize = 2 * 1024 * 1024;
/// Largest message we ever expect: a datagram and its headers.
const MESSAGE: usize = 4096;

/// The time as the TURN crates count it.
struct Clock(Instant);

impl Clock {
    fn now(&self) -> TurnInstant {
        TurnInstant::from_nanos(self.0.elapsed().as_nanos() as i64)
    }
}

/// How long to sleep until `at`, within reason.
fn pause(at: TurnInstant, now: TurnInstant) -> Duration {
    at.saturating_duration_since(now).clamp(Duration::from_millis(1), Duration::from_secs(1))
}

/// Cuts a TCP stream into STUN messages and ChannelData.
#[derive(Default)]
struct Frames(Vec<u8>);

impl Frames {
    fn push(&mut self, data: &[u8]) {
        self.0.extend_from_slice(data);
    }

    /// The next complete message; an error if the stream makes no sense.
    fn next(&mut self) -> Result<Option<Vec<u8>>, &'static str> {
        let &[kind, _, a, b, ..] = self.0.as_slice() else { return Ok(None) };
        let body = usize::from(u16::from_be_bytes([a, b]));
        let length = match kind >> 6 {
            0 => 20 + body,
            // On TCP, ChannelData is padded to four bytes.
            1 => 4 + body.next_multiple_of(4),
            _ => return Err("not a TURN stream"),
        };
        if length > MESSAGE {
            return Err("oversized message");
        }
        Ok((self.0.len() >= length).then(|| self.0.drain(..length).collect()))
    }
}

/// Bytes on their way into a connection.
#[derive(Default)]
struct Outbox(Vec<u8>);

impl Outbox {
    /// Drops the message if too much is waiting already.
    fn push(&mut self, message: &[u8]) {
        if self.0.len() < BACKLOG {
            self.0.extend_from_slice(message);
        }
    }

    fn sent(&mut self, bytes: usize) {
        self.0.drain(..bytes);
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;

    async fn open(users: &Users, target: &tokio::net::UdpSocket, password: &str) -> Relay {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let announced: SocketAddr = "192.0.2.1:8081".parse().unwrap();
        tokio::spawn(serve(listener, users.clone(), vec![announced], target.local_addr().unwrap()));
        Relay::open(vec![address], "ann".into(), password.into(), vec![announced.ip()])
    }

    #[tokio::test]
    async fn only_the_media_port_can_be_reached() {
        let bind = || tokio::net::UdpSocket::bind("127.0.0.1:0");
        let (target, other) = (bind().await.unwrap(), bind().await.unwrap());
        let users = Users::default();
        let ticket = users.admit("ann".into(), "secret".into());
        let mut relay = open(&users, &target, "secret").await;
        assert!(matches!(relay.receive().await, Some(Incoming::Ready { .. })));

        let (announced, foreign) = ("192.0.2.1:8081".parse().unwrap(), other.local_addr().unwrap());
        let mut buffer = [0; 2048];
        // Large and odd sizes, too. The first datagrams are lost while the
        // permission is asked for.
        let data = vec![5; 1201];
        let (n, from) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                relay.send(foreign, vec![6]);
                relay.send(announced, data.clone());
                let wait = tokio::time::timeout(Duration::from_millis(50), target.recv_from(&mut buffer));
                if let Ok(received) = wait.await {
                    return received.unwrap();
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(buffer[..n], data);
        target.send_to(&[9; 1199], from).await.unwrap();
        let Some(Incoming::Data { peer, data }) = relay.receive().await else { panic!("no answer") };
        assert_eq!((peer, data), (announced, vec![9; 1199]));
        for _ in 0..5 {
            relay.send(foreign, vec![6]);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(other.try_recv_from(&mut buffer).is_err());

        // A wrong password, and a right one after the call.
        assert!(open(&users, &target, "guess").await.receive().await.is_none());
        drop(ticket);
        assert!(open(&users, &target, "secret").await.receive().await.is_none());
    }

    /// As many datagrams as a large keyframe has, at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_keyframe_arrives_whole() {
        const COUNT: usize = 1000;
        let target = crate::bind_udp("127.0.0.1:0".parse().unwrap()).unwrap();
        let users = Users::default();
        let _ticket = users.admit("ann".into(), "secret".into());
        let mut relay = open(&users, &target, "secret").await;
        assert!(matches!(relay.receive().await, Some(Incoming::Ready { .. })));
        let announced = "192.0.2.1:8081".parse().unwrap();
        let mut buffer = [0; 2048];
        let from = loop {
            relay.send(announced, vec![0]);
            let wait = tokio::time::timeout(Duration::from_millis(50), target.recv_from(&mut buffer));
            if let Ok(received) = wait.await {
                break received.unwrap().1;
            }
        };
        let limit = Duration::from_secs(3);
        for _ in 0..COUNT {
            relay.send(announced, vec![1; 1200]);
        }
        let mut up = 0;
        while up < COUNT
            && let Ok(Ok((n, _))) = tokio::time::timeout(limit, target.recv_from(&mut buffer)).await
        {
            up += usize::from(n == 1200);
        }
        for _ in 0..COUNT {
            target.send_to(&[2; 1200], from).await.unwrap();
        }
        let mut down = 0;
        while down < COUNT
            && let Ok(Some(Incoming::Data { .. })) = tokio::time::timeout(limit, relay.receive()).await
        {
            down += 1;
        }
        assert_eq!((up, down), (COUNT, COUNT));
    }

    /// One at a time: none may wait for the next one.
    #[tokio::test]
    async fn datagrams_of_any_size_arrive_at_once() {
        let target = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let users = Users::default();
        let _ticket = users.admit("ann".into(), "secret".into());
        let mut relay = open(&users, &target, "secret").await;
        assert!(matches!(relay.receive().await, Some(Incoming::Ready { .. })));
        let announced = "192.0.2.1:8081".parse().unwrap();
        let mut buffer = [0; 2048];
        let from = loop {
            relay.send(announced, vec![0; 100]);
            let wait = tokio::time::timeout(Duration::from_millis(50), target.recv_from(&mut buffer));
            if let Ok(received) = wait.await {
                break received.unwrap().1;
            }
        };
        let limit = Duration::from_millis(100);
        let (mut up, mut down) = (vec![], vec![]);
        for size in 1..70usize {
            relay.send(announced, vec![1; size]);
            let got = tokio::time::timeout(limit, target.recv_from(&mut buffer)).await;
            if !matches!(got, Ok(Ok((n, _))) if n == size) {
                up.push(size);
            }
            target.send_to(&vec![2; size], from).await.unwrap();
            let got = tokio::time::timeout(limit, relay.receive()).await;
            if !matches!(got, Ok(Some(Incoming::Data { data, .. })) if data.len() == size) {
                down.push(size);
            }
        }
        assert_eq!((up, down), (vec![], vec![]));
    }

    #[test]
    fn a_stream_is_cut_into_messages() {
        let stun = [&[0u8, 1, 0, 4][..], &[7; 20]].concat();
        let channel = [0x40, 0, 0, 5, 1, 2, 3, 4, 5, 0, 0, 0];
        let mut frames = Frames::default();
        let mut found = vec![];
        for byte in [&stun[..], &channel, &stun].concat() {
            frames.push(&[byte]);
            found.extend(frames.next().unwrap());
        }
        assert_eq!(found, [stun.clone(), channel.to_vec(), stun]);
        frames.push(b"GET / HTTP/1.1");
        assert!(frames.next().is_err());
        let mut frames = Frames::default();
        frames.push(&[0, 1, 0xff, 0xfc]);
        assert!(frames.next().is_err());
    }
}
