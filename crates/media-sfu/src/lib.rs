//! Selective forwarding unit on top of str0m's sans-I/O WebRTC stack.
//!
//! One task owns one UDP socket and every media session, so there are no
//! locks. Media is forwarded as encoded frames and is never decoded.

pub mod downlink;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use metrics::{counter, gauge};
use sleep_media_core::{DATAGRAM, MAX_TICK, PreciseTimers, rtc_config};
use sleep_protocol::{ChannelId, Track, TrackInfo, TrackSpec, UserId};
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpApi, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction, KeyframeRequestKind, MediaData, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::downlink::{Change, Downlink, FIRST_GUESS, Meter, TICK, TrackId};

pub type SessionId = u64;

/// A session that has not completed ICE and DTLS by then is dropped.
const CONNECT_DEADLINE: Duration = Duration::from_secs(15);
/// Floor between keyframe requests to one sender, however many viewers ask.
const KEYFRAME_INTERVAL: Duration = Duration::from_millis(500);
/// Datagrams handled per wakeup before timers and commands get a turn.
const RECV_BATCH: usize = 64;
/// How often the sender of a video hears what its viewers can take, in case that was lost.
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
    /// The connection of `user` is too slow for this video: they get nothing of it until it is
    /// fast enough again.
    Paused { session: SessionId, user: UserId, track: Track, paused: bool },
    /// The session died on its own (not through [`Sfu::leave`]).
    Closed { session: SessionId, user: UserId, reason: &'static str },
}

enum Command {
    Join {
        session: SessionId,
        user: UserId,
        room: ChannelId,
        offer: String,
        tracks: BTreeMap<String, TrackSpec>,
        reply: oneshot::Sender<Result<String, SfuError>>,
    },
    Answer {
        session: SessionId,
        sdp: String,
    },
    Publish {
        session: SessionId,
        tracks: Vec<TrackSpec>,
    },
    Subscribe {
        session: SessionId,
        tracks: Vec<Track>,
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
                next_track: 1,
            };
            engine.run(command_rx).await
        };
        (Self { commands }, event_rx, engine)
    }

    /// Adds a participant and returns the SDP answer. `tracks` are those in the offer, by mid.
    pub async fn join(
        &self,
        session: SessionId,
        user: UserId,
        room: ChannelId,
        offer: String,
        tracks: BTreeMap<String, TrackSpec>,
    ) -> Result<String, SfuError> {
        let (reply, answer) = oneshot::channel();
        let _ = self.commands.send(Command::Join { session, user, room, offer, tracks, reply });
        answer.await.map_err(|_| SfuError::Stopped)?
    }

    pub fn answer(&self, session: SessionId, sdp: String) {
        let _ = self.commands.send(Command::Answer { session, sdp });
    }

    /// All that the participant sends from now on.
    pub fn publish(&self, session: SessionId, tracks: Vec<TrackSpec>) {
        let _ = self.commands.send(Command::Publish { session, tracks });
    }

    /// All tracks on request that the participant gets from now on, the most important ones
    /// first. Those that do not exist are ignored.
    pub fn subscribe(&self, session: SessionId, tracks: Vec<Track>) {
        let _ = self.commands.send(Command::Subscribe { session, tracks });
    }

    pub fn leave(&self, session: SessionId) {
        let _ = self.commands.send(Command::Leave { session });
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    /// Nobody has asked for it yet.
    Idle,
    ToOpen,
    Opening(Mid),
    Open(Mid),
    ToStop(Mid),
    Stopping,
}

impl State {
    fn mid(self) -> Option<Mid> {
        match self {
            Self::Opening(mid) | Self::Open(mid) => Some(mid),
            _ => None,
        }
    }

    /// Returns false if there is nothing left to do.
    fn stop(&mut self) -> bool {
        match *self {
            Self::Idle | Self::ToOpen => return false,
            Self::Opening(mid) | Self::Open(mid) => *self = Self::ToStop(mid),
            Self::ToStop(_) | Self::Stopping => {}
        }
        true
    }

    /// The next step that needs an offer.
    fn offer(&mut self, api: &mut SdpApi<'_>, is_video: bool, direction: Direction) {
        match *self {
            Self::ToOpen => {
                let kind = if is_video { MediaKind::Video } else { MediaKind::Audio };
                *self = Self::Opening(api.add_media(kind, direction, None, None, None));
            }
            Self::ToStop(mid) => {
                api.stop_media(mid);
                *self = Self::Stopping;
            }
            _ => {}
        }
    }

    /// The offer was answered. Returns false if that was the end of it.
    fn answered(&mut self) -> bool {
        if let Self::Opening(mid) = *self {
            *self = Self::Open(mid);
        }
        *self != Self::Stopping
    }
}

/// What a participant sends to us.
struct TrackIn {
    id: TrackId,
    spec: TrackSpec,
    state: State,
    keyframe_asked: Option<Instant>,
    /// Of a video.
    meter: Meter,
    /// The limit its sender has heard last, and when.
    limit: Option<(u64, Instant)>,
}

/// One remote participant's track as sent to this peer.
struct TrackOut {
    source: SessionId,
    id: TrackId,
    track: Track,
    note: String,
    is_video: bool,
    on_request: bool,
    state: State,
    /// Drop video until a keyframe arrives: anything else is undecodable.
    need_keyframe: bool,
}

impl TrackOut {
    /// One that is about to go may have a successor of the same name.
    fn is(&self, track: &Track) -> bool {
        self.track == *track && !matches!(self.state, State::ToStop(_) | State::Stopping)
    }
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
    /// Of the tracks on request.
    wanted: Vec<TrackId>,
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

    /// A track of somebody else in the room.
    fn offer_track(&mut self, source: SessionId, user_id: UserId, id: TrackId, spec: &TrackSpec) {
        let TrackSpec { name, codec, on_request, note, .. } = spec.clone();
        self.tracks_out.push(TrackOut {
            source,
            id,
            track: Track { user_id, name },
            note,
            is_video: codec.is_video(),
            on_request,
            state: if on_request { State::Idle } else { State::ToOpen },
            need_keyframe: true,
        });
    }

    /// Returns true if it was there.
    fn withdraw_track(&mut self, id: TrackId, now: Instant) -> bool {
        let mut found = false;
        self.tracks_out.retain_mut(|t| {
            let it = t.id == id;
            found |= it;
            !it || t.state.stop()
        });
        if self.wanted.contains(&id) {
            self.want(self.wanted.iter().copied().filter(|w| *w != id).collect(), now);
        }
        found
    }

    fn want(&mut self, wanted: Vec<TrackId>, now: Instant) {
        for t in self.tracks_out.iter_mut().filter(|t| wanted.contains(&t.id)) {
            if t.state == State::Idle {
                t.state = State::ToOpen;
            }
            t.need_keyframe |= !self.wanted.contains(&t.id);
        }
        let is_video = |id: &TrackId| self.tracks_out.iter().any(|t| t.id == *id && t.is_video);
        let videos: Vec<_> = wanted.iter().copied().filter(is_video).collect();
        self.downlink.subscribe(&videos, now);
        if videos.is_empty() {
            self.rtc.bwe().set_bitrate(Bitrate::ZERO, Bitrate::ZERO);
        }
        self.wanted = wanted;
    }

    /// Starts a renegotiation when tracks changed and none is in flight.
    fn negotiate(&mut self) -> Option<(String, Vec<TrackInfo>)> {
        if self.pending.is_some() || !self.connected {
            return None;
        }
        let mut api = self.rtc.sdp_api();
        for t in &mut self.tracks_in {
            t.state.offer(&mut api, t.spec.codec.is_video(), Direction::RecvOnly);
        }
        for t in &mut self.tracks_out {
            t.state.offer(&mut api, t.is_video, Direction::SendOnly);
        }
        let (offer, pending) = api.apply()?;
        self.pending = Some(pending);
        let info = |mid: Mid, track, note: &String| TrackInfo { mid: mid.to_string(), track, note: note.clone() };
        let own = self.tracks_in.iter().filter_map(|t| {
            Some(info(t.state.mid()?, Track { user_id: self.user, name: t.spec.name.clone() }, &t.spec.note))
        });
        let others = self.tracks_out.iter().filter_map(|t| Some(info(t.state.mid()?, t.track.clone(), &t.note)));
        let tracks = own.chain(others).collect();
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
        self.tracks_in.retain_mut(|t| t.state.answered());
        self.tracks_out.retain_mut(|t| t.state.answered());
    }

    fn wants(&self, t: &TrackOut) -> bool {
        !t.on_request || (self.wanted.contains(&t.id) && !self.downlink.is_paused(t.id))
    }

    /// Returns true when the frame was sent.
    fn forward(&mut self, id: TrackId, data: &MediaData) -> bool {
        let Some(i) = self.tracks_out.iter().position(|t| t.id == id) else { return false };
        let State::Open(mid) = self.tracks_out[i].state else { return false };
        if !self.wants(&self.tracks_out[i]) {
            return false;
        }
        let track = &mut self.tracks_out[i];
        if track.is_video {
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

    fn request_keyframe(&mut self, id: TrackId) {
        let Some(track) = self.tracks_in.iter_mut().find(|t| t.id == id && t.spec.codec.is_video()) else {
            return;
        };
        let State::Open(mid) = track.state else { return };
        if track.keyframe_asked.is_some_and(|t| t.elapsed() < KEYFRAME_INTERVAL) {
            return;
        }
        if let Some(mut writer) = self.rtc.writer(mid)
            && writer.request_keyframe(None, KeyframeRequestKind::Pli).is_ok()
        {
            track.keyframe_asked = Some(Instant::now());
        }
    }

    /// Tells the sender of a video how many bits per second its viewers can take. Returns
    /// true if there was something to tell.
    fn tell_limit(&mut self, id: TrackId, limit: u64, now: Instant) -> bool {
        let Some(track) = self.tracks_in.iter_mut().find(|t| t.id == id) else { return false };
        let State::Open(mid) = track.state else { return false };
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
    next_track: TrackId,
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

    /// Fits every video to those who watch it, and pauses it for who is too slow.
    fn balance(&mut self, now: Instant) {
        // With the rate, and what its viewers can take.
        let mut videos = HashMap::new();
        for (id, p) in &mut self.peers {
            for t in p.tracks_in.iter_mut().filter(|t| t.spec.codec.is_video()) {
                videos.insert(t.id, (*id, t.meter.rate(now), UNLIMITED));
            }
        }
        let mut waiting = vec![];
        for (id, p) in self.peers.iter_mut().filter(|(_, p)| !p.wanted.is_empty()) {
            let rate = |video| videos.get(&video).map_or(0, |(_, rate, _)| *rate);
            for (video, change) in p.downlink.tick(now, rate) {
                if let Change::Remeasure(from) = change {
                    p.rtc.bwe().reset(Bitrate::from(from));
                    continue;
                }
                let Some(t) = p.tracks_out.iter_mut().find(|t| t.id == video) else { continue };
                t.need_keyframe = true;
                let (paused, track) = (change == Change::Paused, t.track.clone());
                info!("user {}: video paused: {paused}, {} bit/s of {}", p.user, rate(video), p.downlink.capacity);
                let _ = self.events.send(SfuEvent::Paused { session: *id, user: p.user, track, paused });
            }
            p.rtc.bwe().set_bitrate(Bitrate::ZERO, Bitrate::from(p.downlink.wanted(now, rate)));
            for video in &p.wanted {
                if let Some((.., limit)) = videos.get_mut(video) {
                    *limit = p.downlink.limit(*video, now).unwrap_or(UNLIMITED).min(*limit);
                }
            }
            waiting.push(*id);
        }
        for viewer in waiting {
            self.refresh_video(viewer);
        }
        for (video, (source, _, limit)) in videos {
            if self.peers.get_mut(&source).is_some_and(|p| p.tell_limit(video, limit, now)) {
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
            Command::Join { session, user, room, offer, tracks, reply } => {
                let _ = reply.send(self.join(session, user, room, &offer, tracks));
            }
            Command::Answer { session, sdp } => {
                if let Some(p) = self.peers.get_mut(&session) {
                    p.accept_answer(&sdp);
                    self.refresh_video(session);
                    self.touch(session);
                }
            }
            Command::Publish { session, tracks } => self.publish(session, tracks),
            Command::Subscribe { session, tracks } => {
                if let Some(p) = self.peers.get_mut(&session) {
                    let id = |t: &Track| p.tracks_out.iter().find(|o| o.on_request && o.is(t)).map(|o| o.id);
                    let mut wanted = vec![];
                    for id in tracks.iter().filter_map(id) {
                        if !wanted.contains(&id) {
                            wanted.push(id);
                        }
                    }
                    p.want(wanted, Instant::now());
                    self.refresh_video(session);
                    self.touch(session);
                }
            }
            Command::Leave { session } => self.remove(session),
        }
    }

    fn publish(&mut self, session: SessionId, tracks: Vec<TrackSpec>) {
        let Some(p) = self.peers.get_mut(&session) else { return };
        let mut gone = vec![];
        let is_gone = |t: &TrackIn| matches!(t.state, State::ToStop(_) | State::Stopping);
        p.tracks_in.retain_mut(|t| {
            if is_gone(t) || tracks.contains(&t.spec) {
                return true;
            }
            gone.push(t.id);
            t.state.stop()
        });
        let is_new = |spec: &TrackSpec| !p.tracks_in.iter().any(|t| !is_gone(t) && t.spec == *spec);
        let new: Vec<_> = tracks.into_iter().filter(is_new).collect();
        self.withdraw(&gone);
        for spec in new {
            self.add_track(session, spec, State::ToOpen);
        }
        self.touch(session);
    }

    /// Nobody gets these any more.
    fn withdraw(&mut self, tracks: &[TrackId]) {
        let now = Instant::now();
        let mut affected = vec![];
        for (id, p) in &mut self.peers {
            // Every one of them, not only the first that is found.
            let had = tracks.iter().filter(|t| p.withdraw_track(**t, now)).count();
            if had > 0 {
                affected.push(*id);
            }
        }
        for id in affected {
            self.touch(id);
        }
    }

    /// The others in the room can have it from now on.
    fn add_track(&mut self, session: SessionId, spec: TrackSpec, state: State) {
        let id = self.next_track;
        self.next_track += 1;
        let Some(p) = self.peers.get_mut(&session) else { return };
        let (user, room) = (p.user, p.room);
        let mut affected = vec![];
        for (other, o) in self.peers.iter_mut().filter(|(o, p)| **o != session && p.room == room) {
            o.offer_track(session, user, id, &spec);
            affected.push(*other);
        }
        for other in affected {
            self.touch(other);
        }
        if let Some(p) = self.peers.get_mut(&session) {
            p.tracks_in.push(TrackIn { id, spec, state, keyframe_asked: None, meter: Meter::default(), limit: None });
        }
    }

    fn join(
        &mut self,
        session: SessionId,
        user: UserId,
        room: ChannelId,
        offer: &str,
        tracks: BTreeMap<String, TrackSpec>,
    ) -> Result<String, SfuError> {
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
            wanted: vec![],
            downlink: Downlink::default(),
            closing: None,
        };
        for (id, other) in self.peers.iter().filter(|(_, p)| p.room == room) {
            for t in other.tracks_in.iter().filter(|t| !matches!(t.state, State::ToStop(_) | State::Stopping)) {
                peer.offer_track(*id, other.user, t.id, &t.spec);
            }
        }
        self.peers.insert(session, peer);
        for (mid, spec) in tracks {
            self.add_track(session, spec, State::Open(Mid::from(mid.as_str())));
        }
        self.touch(session);
        gauge!("sfu_sessions").set(self.peers.len() as f64);
        Ok(answer.to_sdp_string())
    }

    fn remove(&mut self, session: SessionId) {
        let Some(gone) = self.peers.remove(&session) else { return };
        self.routes.retain(|_, s| *s != session);
        gauge!("sfu_sessions").set(self.peers.len() as f64);
        self.withdraw(&gone.tracks_in.iter().map(|t| t.id).collect::<Vec<_>>());
    }

    /// Asks for keyframes of all videos that `viewer` cannot go on with otherwise.
    fn refresh_video(&mut self, viewer: SessionId) {
        let Some(p) = self.peers.get(&viewer) else { return };
        let waits = |t: &&TrackOut| t.is_video && t.need_keyframe && t.state.mid().is_some() && p.wants(t);
        let wanted: Vec<_> = p.tracks_out.iter().filter(waits).map(|t| (t.source, t.id)).collect();
        for (source, id) in wanted {
            self.request_keyframe(source, id);
        }
    }

    fn request_keyframe(&mut self, source: SessionId, id: TrackId) {
        if let Some(s) = self.peers.get_mut(&source) {
            s.request_keyframe(id);
        }
        self.touch(source);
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
            Event::MediaData(data) => {
                // Whatever else the client has in its offer is of no interest.
                let Some(t) = p.tracks_in.iter_mut().find(|t| t.state == State::Open(data.mid)) else { return };
                let track = t.id;
                if t.spec.codec.is_video() {
                    t.meter.add(Instant::now(), data.data.len());
                    if !data.contiguous && !data.is_keyframe() {
                        p.request_keyframe(track);
                    }
                }
                let room = p.room;
                let mut sent = vec![];
                for (other, o) in self.peers.iter_mut().filter(|(o, p)| **o != id && p.room == room) {
                    if o.forward(track, &data) {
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
                let source = p.tracks_out.iter().find(|t| t.state == State::Open(req.mid) && p.wants(t));
                if let Some((source, id)) = source.map(|t| (t.source, t.id)) {
                    self.request_keyframe(source, id);
                }
            }
            _ => {}
        }
    }
}
