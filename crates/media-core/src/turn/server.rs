use std::collections::HashMap;
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Semaphore;
use tokio::time::sleep;
use tracing::debug;
use turn_server_proto::api::{DelayedMessageOrChannelSend, SocketAllocateError, TurnServerApi, TurnServerPollRet};
use turn_server_proto::server::TurnServer;
use turn_server_proto::stun::agent::Transmit;
use turn_server_proto::types::transmit::TransmitBuild;
use turn_server_proto::types::{AddressFamily, TransportType};

use super::{Clock, Frames, Outbox, REALM, pause};
use crate::{DATAGRAM, bind_udp};

const CONNECTIONS: usize = 1024;
/// A connection that has not signed in by then is dropped.
const SIGN_IN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// A client in a call sends something all the time.
const IDLE: Duration = Duration::from_secs(60);

/// Who may use the relay: names and passwords.
#[derive(Clone, Default)]
pub struct Users(Arc<Mutex<HashMap<String, String>>>);

/// Permission to use the relay, until it is dropped.
pub struct Ticket {
    users: Users,
    pub username: String,
    pub password: String,
}

impl Users {
    pub fn admit(&self, username: String, password: String) -> Ticket {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).insert(username.clone(), password.clone());
        Ticket { users: self.clone(), username, password }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.users.0.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.username);
    }
}

/// Relays between TCP clients and one UDP socket of ours: `peers` are the
/// addresses it is announced at, and `target` is where it really is. Nothing
/// else can be reached, so this is of no use for getting into the network.
pub async fn serve(listener: TcpListener, users: Users, peers: Vec<SocketAddr>, target: SocketAddr) {
    let (peers, slots) = (Arc::new(peers), Arc::new(Semaphore::new(CONNECTIONS)));
    loop {
        let (stream, client) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                // Out of file descriptors, most likely.
                debug!("turn: {e}");
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        let (users, peers) = (users.clone(), peers.clone());
        tokio::spawn(async move {
            if let Err(e) = relay(stream, client, &users, &peers, target).await {
                debug!("turn client {client}: {e}");
            }
            drop(slot);
        });
    }
}

async fn relay(
    mut stream: TcpStream,
    client: SocketAddr,
    users: &Users,
    peers: &[SocketAddr],
    target: SocketAddr,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let local = stream.local_addr()?;
    let (mut reader, mut writer) = stream.split();
    let clock = Clock(Instant::now());
    // One for each connection: clients cannot affect each other.
    let mut server = TurnServer::new(TransportType::Tcp, local, REALM.into());
    for (name, password) in users.0.lock().unwrap_or_else(PoisonError::into_inner).iter() {
        server.add_user(name.clone(), password.clone());
    }
    // Only a name: what the client sends leaves from `sockets`.
    let relayed = SocketAddr::new(local.ip(), client.port());
    // A socket for each address of the target tells the answers apart.
    let mut sockets: Vec<(SocketAddr, UdpSocket)> = vec![];
    let (mut frames, mut outbox) = (Frames::default(), Outbox::default());
    let (mut buffer, mut datagram) = (vec![0; 64 * 1024], [0; DATAGRAM]);
    let (mut signed_in, mut heard) = (false, Instant::now());
    loop {
        let limit = if signed_in { IDLE } else { SIGN_IN };
        if heard.elapsed() > limit {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let wait = loop {
            let now = clock.now();
            let polled = server.poll(now);
            let mut progress = false;
            while let Some(t) = server.poll_transmit(now) {
                outbox.push(&t.data);
                progress = true;
            }
            match polled {
                TurnServerPollRet::AllocateSocket {
                    transport,
                    listen_addr,
                    client_addr,
                    allocation_transport,
                    family,
                } => {
                    let same = family == if local.is_ipv4() { AddressFamily::IPV4 } else { AddressFamily::IPV6 };
                    let answer = if allocation_transport != TransportType::Udp || signed_in {
                        Err(SocketAllocateError::InsufficientCapacity)
                    } else if !same {
                        Err(SocketAllocateError::AddressFamilyNotSupported)
                    } else {
                        signed_in = true;
                        Ok(relayed)
                    };
                    server.allocated_socket(
                        transport,
                        listen_addr,
                        client_addr,
                        allocation_transport,
                        family,
                        answer,
                        now,
                    );
                }
                TurnServerPollRet::WaitUntil(at) if !progress => break pause(at, now),
                TurnServerPollRet::WaitUntil(_) => {}
                // The allocation is gone, or something we never offered.
                _ => return Ok(()),
            }
        };
        tokio::select! {
            n = reader.read(&mut buffer) => {
                let n = n?;
                if n == 0 {
                    return Ok(());
                }
                if signed_in {
                    heard = Instant::now();
                }
                frames.push(&buffer[..n]);
                while let Some(frame) = frames.next().map_err(io::Error::other)? {
                    let t = Transmit::new(frame, TransportType::Tcp, client, local);
                    let Some(t) = server.recv(t, clock.now()).map(TransmitBuild::build) else { continue };
                    if t.transport == TransportType::Tcp {
                        outbox.push(&t.data);
                    } else if peers.contains(&t.to) {
                        let known = sockets.iter().position(|(peer, _)| *peer == t.to);
                        let i = match known {
                            Some(i) => i,
                            None => {
                                let socket = bind_udp(SocketAddr::new(target.ip(), 0))?;
                                socket.connect(target).await?;
                                sockets.push((t.to, socket));
                                sockets.len() - 1
                            }
                        };
                        // As with any datagram, a loss is not an error.
                        let _ = sockets[i].1.try_send(&t.data);
                    }
                }
            }
            (peer, n) = receive(&sockets, &mut datagram) => {
                let t = Transmit::new(&datagram[..n], TransportType::Udp, peer, relayed);
                let built: Option<TransmitBuild<DelayedMessageOrChannelSend<_>>> = server.recv(t, clock.now());
                if let Some(t) = built {
                    outbox.push(&t.build().data);
                }
            }
            n = writer.write(&outbox.0), if !outbox.0.is_empty() => outbox.sent(n?),
            () = sleep(wait) => {}
        }
    }
}

/// The next datagram on any of the sockets.
async fn receive(sockets: &[(SocketAddr, UdpSocket)], buffer: &mut [u8]) -> (SocketAddr, usize) {
    poll_fn(|cx| {
        for (peer, socket) in sockets {
            let mut buffer = ReadBuf::new(buffer);
            // Errors are those of earlier sends; `poll_recv` then waits again.
            while let Poll::Ready(result) = socket.poll_recv(cx, &mut buffer) {
                if result.is_ok() {
                    return Poll::Ready((*peer, buffer.filled().len()));
                }
            }
        }
        Poll::Pending
    })
    .await
}
