//! Selective forwarding unit on top of str0m's sans-I/O WebRTC stack.
//!
//! One task owns one UDP socket and every media session, so there are no
//! locks. Media is forwarded as encoded frames and is never decoded.

mod downlink;

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use metrics::{counter, gauge};
use sleep_media_core::{DATAGRAM, MAX_TICK, PreciseTimers, rtc_config};
use sleep_protocol::{ChannelId, TrackInfo, TrackKind, UserId};
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction, KeyframeRequestKind, MediaData, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::downlink::{Change, Downlink, FIRST_GUESS, Meter, TICK};

pub type SessionId = u64;

/// A session that has not completed ICE and DTLS by then is dropped.
const CONNECT_DEADLINE: Duration = Duration::from_secs(15);
/// Floor between keyframe requests to one sender, however many viewers ask.
const KEYFRAME_INTERVAL: Duration = Duration::from_millis(500);
/// Datagrams handled per wakeup before timers and commands get a turn.
const RECV_BATCH: usize = 64;
/// How often the sender of a screen hears what its viewers can take, in case that was lost.
const LIMIT_INTERVAL: Duration = Duration::from_secs(1);
/// If no viewer is too slow. A number, as there is no message for that.
const UNLIMITED: u64 = 1_000_000_000;

#[derive(Debug, thiserror::Error)]
pub enum SfuError {
    #[error("invalid SDP offer")]
    BadOffer,
    #[error("media engine is not running")]
    Stopped,
}

#[derive(Debug)]
pub enum SfuEvent {
    /// Must be delivered to the client, which replies through [`Sfu::answer`].
    Offer { session: SessionId, user: UserId, sdp: String, tracks: Vec<TrackInfo> },
    /// The connection of `user` is too slow for the screen of `source`: they only get its
    /// sound until it is fast enough again.
    Paused { session: SessionId, user: UserId, source: UserId, paused: bool },
    /// The session died on its own (not through [`Sfu::leave`]).
    Closed { session: SessionId, user: UserId, reason: &'static str },
}

enum Command {
    Join {
        session: SessionId,
        user: UserId,
        room: ChannelId,
        offer: String,
        reply: oneshot::Sender<Result<String, SfuError>>,
    },
    Answer {
        session: SessionId,
        sdp: String,
    },
    Watch {
        session: SessionId,
        target: Option<UserId>,
    },
    Leave {
        session: SessionId,
    },
}

/// Cheap handle to the media task.
#[derive(Clone)]
pub struct Sfu {
    commands: mpsc::UnboundedSender<Command>,
}

impl Sfu {
    /// `candidates` are the addresses clients can reach `socket` at. The
    /// returned future is the engine; the socket registers with the runtime
    /// that polls it.
    pub fn new(
        socket: std::net::UdpSocket,
        candidates: Vec<SocketAddr>,
    ) -> (Self, mpsc::UnboundedReceiver<SfuEvent>, impl Future<Output = io::Result<()>> + Send) {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, event_rx) = mpsc::unbounded_channel();
        let engine = async move {
            let _timers = PreciseTimers::new();
            let engine = Engine {
                socket: UdpSocket::from_std(socket)?,
                candidates,
                events,
                peers: HashMap::new(),
                routes: HashMap::new(),
                dirty: VecDeque::new(),
                balance_at: Instant::now(),
            };
            engine.run(command_rx).await
        };
        (Self { commands }, event_rx, engine)
    }

    /// Adds a participant and returns the SDP answer.
    pub async fn join(
        &self,
        session: SessionId,
        user: UserId,
        room: ChannelId,
        offer: String,
    ) -> Result<String, SfuError> {
        let (reply, answer) = oneshot::channel();
        let _ = self.commands.send(Command::Join { session, user, room, offer, reply });
        answer.await.map_err(|_| SfuError::Stopped)?
    }

    pub fn answer(&self, session: SessionId, sdp: String) {
        let _ = self.commands.send(Command::Answer { session, sdp });
    }

    pub fn watch(&self, session: SessionId, target: Option<UserId>) {
        let _ = self.commands.send(Command::Watch { session, target });
    }

    pub fn leave(&self, session: SessionId) {
        let _ = self.commands.send(Command::Leave { session });
    }
}

struct TrackIn {
    mid: Mid,
    kind: TrackKind,
    keyframe_asked: Option<Instant>,
    /// Of a screen.
    meter: Meter,
    /// The limit its sender has heard last, and when.
    limit: Option<(u64, Instant)>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum OutState {
    ToOpen,
    Opening(Mid),
    Open(Mid),
    ToStop(Mid),
    Stopping(Mid),
}

/// One remote participant's track as sent to this peer.
struct TrackOut {
    source: SessionId,
    source_mid: Mid,
    user: UserId,
    kind: TrackKind,
    state: OutState,
    /// Drop video until a keyframe arrives: anything else is undecodable.
    need_keyframe: bool,
}

struct Peer {
    user: UserId,
    room: ChannelId,
    rtc: Rtc,
    joined: Instant,
    connected: bool,
    next: Instant,
    queued: bool,
    tracks_in: Vec<TrackIn>,
    tracks_out: Vec<TrackOut>,
    pending: Option<SdpPendingOffer>,
    watching: Option<UserId>,
    downlink: Downlink,
    closing: Option<&'static str>,
}

impl Peer {
    fn input(&mut self, input: Input) {
        if let Err(e) = self.rtc.handle_input(input) {
            debug!("session of user {}: {e}", self.user);
            self.closing.get_or_insert("media error");
        }
    }

    fn subscribe(&mut self, source: SessionId, user: UserId, mid: Mid, kind: TrackKind) {
        self.tracks_out.push(TrackOut {
            source,
            source_mid: mid,
            user,
            kind,
            state: OutState::ToOpen,
            need_keyframe: true,
        });
    }

    fn unsubscribe(&mut self, source: SessionId) {
        self.tracks_out.retain_mut(|t| {
            if t.source != source {
                return true;
            }
            match t.state {
                OutState::ToOpen => return false,
                OutState::Opening(m) | OutState::Open(m) => t.state = OutState::ToStop(m),
                OutState::ToStop(_) | OutState::Stopping(_) => {}
            }
            true
        });
    }

    /// Starts a renegotiation when tracks changed and none is in flight.
    fn negotiate(&mut self) -> Option<(String, Vec<TrackInfo>)> {
        if self.pending.is_some() || !self.connected {
            return None;
        }
        let mut api = self.rtc.sdp_api();
        for t in &mut self.tracks_out {
            match t.state {
                OutState::ToOpen => {
                    let kind = match t.kind {
                        TrackKind::Voice | TrackKind::ScreenSound | TrackKind::Sounds => MediaKind::Audio,
                        TrackKind::Screen => MediaKind::Video,
                    };
                    t.state = OutState::Opening(api.add_media(kind, Direction::SendOnly, None, None, None));
                }
                OutState::ToStop(mid) => {
                    api.stop_media(mid);
                    t.state = OutState::Stopping(mid);
                }
                _ => {}
            }
        }
        let (offer, pending) = api.apply()?;
        self.pending = Some(pending);
        let tracks = self
            .tracks_out
            .iter()
            .filter_map(|t| match t.state {
                OutState::Opening(m) | OutState::Open(m) => {
                    Some(TrackInfo { mid: m.to_string(), user_id: t.user, kind: t.kind })
                }
                _ => None,
            })
            .collect();
        Some((offer.to_sdp_string(), tracks))
    }

    fn accept_answer(&mut self, sdp: &str) {
        let Some(pending) = self.pending.take() else { return };
        let accepted = SdpAnswer::from_sdp_string(sdp)
            .ok()
            .is_some_and(|answer| self.rtc.sdp_api().accept_answer(pending, answer).is_ok());
        if !accepted {
            self.closing.get_or_insert("bad SDP answer");
            return;
        }
        self.tracks_out.retain_mut(|t| {
            if let OutState::Opening(m) = t.state {
                t.state = OutState::Open(m);
            }
            !matches!(t.state, OutState::Stopping(_))
        });
    }

    fn wants(&self, t: &TrackOut) -> bool {
        match t.kind {
            TrackKind::Voice | TrackKind::Sounds => true,
            TrackKind::Screen => self.watching == Some(t.user) && !self.downlink.is_paused(),
            TrackKind::ScreenSound => self.watching == Some(t.user),
        }
    }

    /// Returns true when the frame was sent.
    fn forward(&mut self, source: SessionId, data: &MediaData) -> bool {
        let Some(i) = self.tracks_out.iter().position(|t| t.source == source && t.source_mid == data.mid) else {
            return false;
        };
        let OutState::Open(mid) = self.tracks_out[i].state else { return false };
        if !self.wants(&self.tracks_out[i]) {
            return false;
        }
        let track = &mut self.tracks_out[i];
        if track.kind == TrackKind::Screen {
            if data.is_keyframe() {
                track.need_keyframe = false;
            } else if !data.contiguous {
                track.need_keyframe = true;
            }
            if track.need_keyframe {
                return false;
            }
        }
        let Some(writer) = self.rtc.writer(mid) else { return false };
        let Some(pt) = writer.match_params(data.params) else { return false };
        if let Err(e) = writer.write(pt, data.network_time, data.time, data.data.clone()) {
            debug!("forward to user {}: {e}", self.user);
            self.closing.get_or_insert("media error");
            return false;
        }
        true
    }

    fn request_keyframe(&mut self, mid: Mid) {
        let Some(track) = self.tracks_in.iter_mut().find(|t| t.mid == mid && t.kind == TrackKind::Screen) else {
            return;
        };
        if track.keyframe_asked.is_some_and(|t| t.elapsed() < KEYFRAME_INTERVAL) {
            return;
        }
        if let Some(mut writer) = self.rtc.writer(mid)
            && writer.request_keyframe(None, KeyframeRequestKind::Pli).is_ok()
        {
            track.keyframe_asked = Some(Instant::now());
        }
    }

    /// Tells the sender of a screen how many bits per second its viewers can take. Returns
    /// true if there was something to tell.
    fn tell_limit(&mut self, mid: Mid, limit: u64, now: Instant) -> bool {
        let Some(track) = self.tracks_in.iter_mut().find(|t| t.mid == mid) else { return false };
        if track.limit.is_some_and(|(told, at)| told.abs_diff(limit) <= told / 20 && now - at < LIMIT_INTERVAL) {
            return false;
        }
        let mut api = self.rtc.direct_api();
        // There is none before the first packet.
        let Some(stream) = api.stream_rx_by_mid(mid, None) else { return false };
        stream.request_remb(Bitrate::from(limit));
        track.limit = Some((limit, now));
        true
    }
}

struct Engine {
    socket: UdpSocket,
    candidates: Vec<SocketAddr>,
    events: mpsc::UnboundedSender<SfuEvent>,
    peers: HashMap<SessionId, Peer>,
    /// Remote address → session, so established flows skip the ICE lookup.
    routes: HashMap<SocketAddr, SessionId>,
    /// Sessions whose `poll_output` has to be drained.
    dirty: VecDeque<SessionId>,
    /// When to look at the connections of viewers again.
    balance_at: Instant,
}

impl Engine {
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) -> io::Result<()> {
        info!("SFU listening on {}, candidates {:?}", self.socket.local_addr()?, self.candidates);
        let mut buf = [0u8; DATAGRAM];
        loop {
            self.flush().await;
            let next = self.peers.values().map(|p| p.next).min();
            let deadline = next.unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
            tokio::select! {
                command = commands.recv() => match command {
                    Some(c) => self.command(c),
                    None => return Ok(()),
                },
                ready = self.socket.readable() => {
                    ready?;
                    for _ in 0..RECV_BATCH {
                        match self.socket.try_recv_from(&mut buf) {
                            Ok((n, source)) => self.datagram(source, &buf[..n]),
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            // e.g. ICMP errors surfaced on Windows; never fatal.
                            Err(e) => { debug!("udp recv: {e}"); break }
                        }
                    }
                }
                _ = tokio::time::sleep_until(deadline.into()) => {}
            }
            self.timers();
        }
    }

    fn touch(&mut self, session: SessionId) {
        if let Some(p) = self.peers.get_mut(&session)
            && !p.queued
        {
            p.queued = true;
            self.dirty.push_back(session);
        }
    }

    fn timers(&mut self) {
        let now = Instant::now();
        let due: Vec<_> = self.peers.iter().filter(|(_, p)| p.next <= now).map(|(id, _)| *id).collect();
        for id in due {
            if let Some(p) = self.peers.get_mut(&id) {
                p.input(Input::Timeout(now));
                if !p.connected && now - p.joined > CONNECT_DEADLINE {
                    p.closing.get_or_insert("connection timed out");
                }
            }
            self.touch(id);
        }
        if self.balance_at <= now {
            self.balance_at = now + TICK;
            self.balance(now);
        }
    }

    /// Fits every screen to those who watch it, and pauses it for who is too slow.
    fn balance(&mut self, now: Instant) {
        let mut screens = vec![];
        for (id, p) in &mut self.peers {
            if let Some(t) = p.tracks_in.iter_mut().find(|t| t.kind == TrackKind::Screen) {
                screens.push((*id, p.user, p.room, t.mid, t.meter.rate(now)));
            }
        }
        for (source, user, room, mid, rate) in screens {
            let mut limit = UNLIMITED;
            let mut waiting = None;
            for (id, p) in self.peers.iter_mut().filter(|(_, p)| p.room == room && p.watching == Some(user)) {
                let capacity = p.downlink.capacity;
                let change = p.downlink.tick(now, rate);
                if let Some(Change::Remeasure(from)) = change {
                    p.rtc.bwe().reset(Bitrate::from(from));
                } else if change.is_some() {
                    let paused = p.downlink.is_paused();
                    info!("user {}: screen paused: {paused}, {rate} bit/s of {capacity}", p.user);
                    let _ = self.events.send(SfuEvent::Paused { session: *id, user: p.user, source: user, paused });
                    p.tracks_out.iter_mut().for_each(|t| t.need_keyframe = true);
                }
                p.rtc.bwe().set_bitrate(Bitrate::ZERO, Bitrate::from(p.downlink.wanted(now, rate)));
                limit = limit.min(p.downlink.limit(now).unwrap_or(UNLIMITED));
                if p.tracks_out.iter().any(|t| t.kind == TrackKind::Screen && t.need_keyframe && p.wants(t)) {
                    waiting = Some(*id);
                }
            }
            if let Some(viewer) = waiting {
                self.refresh_video(viewer);
            }
            if self.peers.get_mut(&source).is_some_and(|p| p.tell_limit(mid, limit, now)) {
                self.touch(source);
            }
        }
    }

    fn datagram(&mut self, source: SocketAddr, data: &[u8]) {
        counter!("sfu_received_bytes_total").increment(data.len() as u64);
        let Ok(contents) = data.try_into() else { return };
        // The socket is bound to a wildcard, so the destination is inferred:
        // loopback peers used the loopback candidate, everyone else a real one.
        let Some(destination) = self
            .candidates
            .iter()
            .find(|c| c.is_ipv4() == source.is_ipv4() && c.ip().is_loopback() == source.ip().is_loopback())
            .or_else(|| self.candidates.first())
        else {
            return;
        };
        let input = Input::Receive(
            Instant::now(),
            Receive { proto: Protocol::Udp, source, destination: *destination, contents },
        );
        let known = self.routes.get(&source).copied();
        let session = known
            .filter(|id| self.peers.get(id).is_some_and(|p| p.rtc.accepts(&input)))
            .or_else(|| self.peers.iter().find(|(_, p)| p.rtc.accepts(&input)).map(|(id, _)| *id));
        let Some(session) = session else { return };
        if known != Some(session) {
            self.routes.insert(source, session);
        }
        if let Some(p) = self.peers.get_mut(&session) {
            p.input(input);
        }
        self.touch(session);
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Join { session, user, room, offer, reply } => {
                let _ = reply.send(self.join(session, user, room, &offer));
            }
            Command::Answer { session, sdp } => {
                if let Some(p) = self.peers.get_mut(&session) {
                    p.accept_answer(&sdp);
                    self.refresh_video(session);
                    self.touch(session);
                }
            }
            Command::Watch { session, target } => {
                if let Some(p) = self.peers.get_mut(&session) {
                    p.watching = target;
                    p.downlink.restart(Instant::now());
                    if target.is_none() {
                        p.rtc.bwe().set_bitrate(Bitrate::ZERO, Bitrate::ZERO);
                    }
                    for t in &mut p.tracks_out {
                        t.need_keyframe = true;
                    }
                    self.refresh_video(session);
                }
            }
            Command::Leave { session } => self.remove(session),
        }
    }

    fn join(&mut self, session: SessionId, user: UserId, room: ChannelId, offer: &str) -> Result<String, SfuError> {
        let offer = SdpOffer::from_sdp_string(offer).map_err(|_| SfuError::BadOffer)?;
        let now = Instant::now();
        let mut rtc = rtc_config().set_ice_lite(true).enable_bwe(Some(Bitrate::from(FIRST_GUESS))).build(now);
        for c in &self.candidates {
            if let Ok(c) = Candidate::host(*c, "udp") {
                rtc.add_local_candidate(c);
            }
        }
        let answer = rtc.sdp_api().accept_offer(offer).map_err(|_| SfuError::BadOffer)?;

        let mut peer = Peer {
            user,
            room,
            rtc,
            joined: now,
            connected: false,
            next: now,
            queued: false,
            tracks_in: vec![],
            tracks_out: vec![],
            pending: None,
            watching: None,
            downlink: Downlink::new(now),
            closing: None,
        };
        for (id, other) in self.peers.iter().filter(|(_, p)| p.room == room) {
            for t in &other.tracks_in {
                peer.subscribe(*id, other.user, t.mid, t.kind);
            }
        }
        self.peers.insert(session, peer);
        self.touch(session);
        gauge!("sfu_sessions").set(self.peers.len() as f64);
        Ok(answer.to_sdp_string())
    }

    fn remove(&mut self, session: SessionId) {
        if self.peers.remove(&session).is_none() {
            return;
        }
        self.routes.retain(|_, s| *s != session);
        gauge!("sfu_sessions").set(self.peers.len() as f64);
        let affected: Vec<_> = self
            .peers
            .iter_mut()
            .filter(|(_, p)| p.tracks_out.iter().any(|t| t.source == session))
            .map(|(id, p)| {
                p.unsubscribe(session);
                *id
            })
            .collect();
        for id in affected {
            self.touch(id);
        }
    }

    /// Asks the sender of the screen `viewer` watches for a keyframe.
    fn refresh_video(&mut self, viewer: SessionId) {
        let Some(p) = self.peers.get(&viewer) else { return };
        let wanted = p
            .tracks_out
            .iter()
            .find(|t| t.kind == TrackKind::Screen && t.need_keyframe && p.wants(t))
            .map(|t| (t.source, t.source_mid));
        if let Some((source, mid)) = wanted {
            if let Some(s) = self.peers.get_mut(&source) {
                s.request_keyframe(mid);
            }
            self.touch(source);
        }
    }

    /// Drains every session with pending output, including the ones that
    /// become dirty through forwarding.
    async fn flush(&mut self) {
        while let Some(id) = self.dirty.pop_front() {
            if let Some(p) = self.peers.get_mut(&id) {
                p.queued = false;
            }
            while let Some(p) = self.peers.get_mut(&id) {
                if p.closing.is_none() && !p.rtc.is_alive() {
                    p.closing = Some("connection closed");
                }
                if let Some(reason) = p.closing {
                    let user = p.user;
                    self.remove(id);
                    info!("session {id} of user {user} closed: {reason}");
                    let _ = self.events.send(SfuEvent::Closed { session: id, user, reason });
                    break;
                }
                if let Some((sdp, tracks)) = p.negotiate() {
                    let _ = self.events.send(SfuEvent::Offer { session: id, user: p.user, sdp, tracks });
                }
                match p.rtc.poll_output() {
                    Ok(Output::Timeout(t)) => {
                        p.next = t.min(Instant::now() + MAX_TICK);
                        break;
                    }
                    Ok(Output::Transmit(t)) => {
                        counter!("sfu_sent_bytes_total").increment(t.contents.len() as u64);
                        if let Err(e) = self.socket.send_to(&t.contents, t.destination).await {
                            debug!("udp send to {}: {e}", t.destination);
                        }
                    }
                    Ok(Output::Event(e)) => self.event(id, e),
                    Err(e) => {
                        warn!("session {id}: {e}");
                        p.closing = Some("media error");
                    }
                }
            }
        }
    }

    fn event(&mut self, id: SessionId, event: Event) {
        let Some(p) = self.peers.get_mut(&id) else { return };
        match event {
            Event::Connected => p.connected = true,
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                p.closing.get_or_insert("connection lost");
            }
            Event::MediaAdded(m) => {
                let known = |kind| p.tracks_in.iter().any(|t| t.kind == kind);
                // In the order of the offer: the voice, the sound of the screen, clips.
                let kind = match m.kind {
                    MediaKind::Audio if known(TrackKind::ScreenSound) => TrackKind::Sounds,
                    MediaKind::Audio if known(TrackKind::Voice) => TrackKind::ScreenSound,
                    MediaKind::Audio => TrackKind::Voice,
                    MediaKind::Video => TrackKind::Screen,
                };
                // Only the client's own offer adds receiving media, and one
                // track per kind is all the protocol allows.
                if m.direction.is_receiving() && !known(kind) {
                    p.tracks_in.push(TrackIn {
                        mid: m.mid,
                        kind,
                        keyframe_asked: None,
                        meter: Meter::default(),
                        limit: None,
                    });
                    let (user, room) = (p.user, p.room);
                    let others: Vec<_> =
                        self.peers.iter().filter(|(o, p)| **o != id && p.room == room).map(|(o, _)| *o).collect();
                    for other in others {
                        if let Some(o) = self.peers.get_mut(&other) {
                            o.subscribe(id, user, m.mid, kind);
                        }
                        self.touch(other);
                    }
                }
            }
            Event::MediaData(data) => {
                if !data.contiguous && !data.is_keyframe() {
                    p.request_keyframe(data.mid);
                }
                if let Some(t) = p.tracks_in.iter_mut().find(|t| t.mid == data.mid && t.kind == TrackKind::Screen) {
                    t.meter.add(Instant::now(), data.data.len());
                }
                let room = p.room;
                let mut sent = vec![];
                for (other, o) in self.peers.iter_mut().filter(|(o, p)| **o != id && p.room == room) {
                    if o.forward(id, &data) {
                        sent.push(*other);
                    }
                }
                counter!("sfu_forwarded_frames_total").increment(sent.len() as u64);
                for other in sent {
                    self.touch(other);
                }
            }
            Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. }) => {
                debug!("user {} can take {estimate}", p.user);
                p.downlink.capacity = estimate.as_u64();
            }
            // Late, if the picture is paused.
            Event::KeyframeRequest(req) => {
                let source = p
                    .tracks_out
                    .iter()
                    .find(|t| t.state == OutState::Open(req.mid) && p.wants(t))
                    .map(|t| (t.source, t.source_mid));
                if let Some((source, mid)) = source {
                    if let Some(s) = self.peers.get_mut(&source) {
                        s.request_keyframe(mid);
                    }
                    self.touch(source);
                }
            }
            _ => {}
        }
    }
}
