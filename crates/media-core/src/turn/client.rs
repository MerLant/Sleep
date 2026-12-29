use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tracing::{debug, info};
use turn_client_proto::api::{TurnConfig, TurnEvent, TurnPollRet, TurnRecvRet};
use turn_client_proto::prelude::*;
use turn_client_proto::stun::agent::Transmit;
use turn_client_proto::tcp::TurnClientTcp;
use turn_client_proto::types::{AddressFamily, TransportType, TurnCredentials};

use super::{Clock, Frames, Outbox, pause};

const CONNECT: Duration = Duration::from_secs(3);
/// Datagrams between the peer and the connection, each way: a 4K keyframe
/// comes at once.
const QUEUE: usize = 2048;

pub enum Incoming {
    /// The server relays for us; `relayed` is our address as others see it.
    Ready {
        relayed: SocketAddr,
        local: SocketAddr,
    },
    Data {
        peer: SocketAddr,
        data: Vec<u8>,
    },
}

/// A connection to a TURN server. Dropping it closes the connection.
pub struct Relay {
    outgoing: mpsc::Sender<(SocketAddr, Vec<u8>)>,
    incoming: mpsc::Receiver<Incoming>,
}

impl Relay {
    /// Tries `servers` one after another in the background. The relay is ready
    /// once datagrams can go to `peers`.
    pub fn open(servers: Vec<SocketAddr>, username: String, password: String, peers: Vec<IpAddr>) -> Self {
        let (outgoing, mut to_send) = mpsc::channel(QUEUE);
        let (received, incoming) = mpsc::channel(QUEUE);
        tokio::spawn(async move {
            for server in servers {
                let stream = match timeout(CONNECT, TcpStream::connect(server)).await {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(e)) => {
                        debug!("turn server {server}: {e}");
                        continue;
                    }
                    Err(_) => {
                        debug!("turn server {server} does not answer");
                        continue;
                    }
                };
                info!("no direct connection, relaying through {server}");
                let credentials = TurnCredentials::new(&username, &password);
                if let Err(e) = run(stream, credentials, &peers, &mut to_send, &received).await {
                    info!("relay: {e}");
                }
                return;
            }
        });
        Self { outgoing, incoming }
    }

    /// Like UDP: what does not fit is lost.
    pub fn send(&self, peer: SocketAddr, data: Vec<u8>) {
        let _ = self.outgoing.try_send((peer, data));
    }

    /// `None` once the connection is gone.
    pub async fn receive(&mut self) -> Option<Incoming> {
        self.incoming.recv().await
    }
}

async fn run(
    mut stream: TcpStream,
    credentials: TurnCredentials,
    peers: &[IpAddr],
    to_send: &mut mpsc::Receiver<(SocketAddr, Vec<u8>)>,
    received: &mpsc::Sender<Incoming>,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let (local, remote) = (stream.local_addr()?, stream.peer_addr()?);
    let (mut reader, mut writer) = stream.split();
    let clock = Clock(Instant::now());
    let mut config = TurnConfig::new(credentials);
    config.set_address_family(if remote.is_ipv4() { AddressFamily::IPV4 } else { AddressFamily::IPV6 });
    let mut client = TurnClientTcp::allocate(local, remote, config);
    let peers: Vec<_> = peers.iter().filter(|p| p.is_ipv4() == remote.is_ipv4()).collect();
    let (mut allocated, mut answers) = (None, 0);
    let mut channels = vec![];
    let (mut frames, mut outbox, mut buffer) = (Frames::default(), Outbox::default(), vec![0; 64 * 1024]);
    loop {
        let wait = loop {
            let now = clock.now();
            let polled = client.poll(now);
            let mut progress = false;
            while let Some(t) = client.poll_transmit(now) {
                outbox.push(&t.data);
                progress = true;
            }
            while let Some(event) = client.poll_event() {
                progress = true;
                match event {
                    TurnEvent::AllocationCreated(_, relayed) => {
                        allocated = Some(relayed);
                        for peer in &peers {
                            let _ = client.create_permission(TransportType::Udp, **peer, now);
                        }
                    }
                    TurnEvent::PermissionCreated(..) | TurnEvent::PermissionCreateFailed(..) => answers += 1,
                    TurnEvent::AllocationCreateFailed(_) => {
                        return Err(io::Error::other("the server refused to relay"));
                    }
                    _ => {}
                }
            }
            if let Some(relayed) = allocated.take_if(|_| answers >= peers.len()) {
                let _ = received.send(Incoming::Ready { relayed, local }).await;
            }
            match polled {
                TurnPollRet::Closed => return Err(io::Error::other("closed by the server")),
                TurnPollRet::WaitUntil(at) if !progress => break pause(at, now),
                _ => {}
            }
        };
        tokio::select! {
            next = to_send.recv() => {
                let Some((peer, data)) = next else { return Ok(()) };
                let now = clock.now();
                if client.have_permission(TransportType::Udp, peer.ip()) {
                    // Shorter headers from now on. The client renews the channel.
                    if !channels.contains(&peer) && client.bind_channel(TransportType::Udp, peer, now).is_ok() {
                        channels.push(peer);
                    }
                    if let Ok(Some(t)) = client.send_to(TransportType::Udp, peer, data, now) {
                        outbox.push(&t.build().data);
                    }
                } else {
                    // Not one of `peers`. The datagram is lost; ICE repeats its checks.
                    let _ = client.create_permission(TransportType::Udp, peer.ip(), now);
                }
            }
            n = reader.read(&mut buffer) => {
                let n = n?;
                if n == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                frames.push(&buffer[..n]);
                while let Some(frame) = frames.next().map_err(io::Error::other)? {
                    let t = Transmit::new(frame, TransportType::Tcp, remote, local);
                    if let TurnRecvRet::PeerData(d) = client.recv(t, clock.now()) {
                        let _ = received.try_send(Incoming::Data { peer: d.peer, data: d.data().to_vec() });
                    }
                }
            }
            n = writer.write(&outbox.0), if !outbox.0.is_empty() => outbox.sent(n?),
            () = sleep(wait) => {}
        }
    }
}
