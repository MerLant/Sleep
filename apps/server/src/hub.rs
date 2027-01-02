//! Runtime state: live connections, presence and voice membership.
//! Everything here is rebuilt from scratch after a restart.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::ws::Utf8Bytes;
use dashmap::DashMap;
use metrics::{counter, gauge};
use sleep_media_core::turn::{Ticket, Users};
use sleep_media_sfu::{SessionId, Sfu, SfuEvent};
use sleep_protocol::*;
use tokio::sync::mpsc;
use tracing::warn;

use crate::Shared;

pub type ConnId = u64;

/// Events a client may lag behind by before it is disconnected; it then
/// reconnects and gets a fresh snapshot instead of an unbounded backlog.
const OUTBOX: usize = 512;

struct Conn {
    /// Which login session opened it, so that logout can close it.
    token: [u8; 32],
    outbox: mpsc::Sender<Utf8Bytes>,
}

/// The TURN server and who may use it.
pub struct TurnAccess {
    pub users: Users,
    pub addresses: Vec<SocketAddr>,
}

struct Voice {
    session: SessionId,
    conn: ConnId,
    state: VoiceState,
    /// Valid as long as the session.
    _ticket: Option<Ticket>,
}

pub struct Hub {
    sfu: Sfu,
    turn: Option<TurnAccess>,
    next_id: AtomicU64,
    conns: DashMap<ConnId, Conn>,
    online: DashMap<UserId, usize>,
    /// One voice session per user, across all their devices.
    voice: DashMap<UserId, Voice>,
}

fn encode(event: &ServerEvent) -> Option<Utf8Bytes> {
    serde_json::to_string(event).inspect_err(|e| warn!("encoding event: {e}")).ok().map(Into::into)
}

impl Hub {
    pub fn new(sfu: Sfu, turn: Option<TurnAccess>) -> Self {
        Self {
            sfu,
            turn,
            next_id: AtomicU64::new(1),
            conns: DashMap::new(),
            online: DashMap::new(),
            voice: DashMap::new(),
        }
    }

    pub fn connect(&self, user: UserId, token: [u8; 32]) -> (ConnId, mpsc::Receiver<Utf8Bytes>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (outbox, inbox) = mpsc::channel(OUTBOX);
        self.conns.insert(id, Conn { token, outbox });
        gauge!("ws_connections").set(self.conns.len() as f64);
        let first = {
            let mut n = self.online.entry(user).or_insert(0);
            *n += 1;
            *n == 1
        };
        if first {
            self.broadcast(&ServerEvent::Presence { user_id: user, online: true });
        }
        (id, inbox)
    }

    pub fn disconnect(&self, id: ConnId, user: UserId) {
        self.conns.remove(&id);
        gauge!("ws_connections").set(self.conns.len() as f64);
        self.leave_voice(user, |v| v.conn == id);
        if let Some(mut n) = self.online.get_mut(&user) {
            *n = n.saturating_sub(1);
        }
        if self.online.remove_if(&user, |_, n| *n == 0).is_some() {
            self.broadcast(&ServerEvent::Presence { user_id: user, online: false });
        }
    }

    /// Closes the connections opened with this login token.
    pub fn close_token(&self, token: &[u8; 32]) {
        // Dropping the outbox ends the socket task, which then cleans up.
        self.conns.retain(|_, c| c.token != *token);
    }

    pub fn online(&self) -> Vec<UserId> {
        self.online.iter().map(|e| *e.key()).collect()
    }

    pub fn voice_states(&self) -> Vec<VoiceState> {
        self.voice.iter().map(|v| v.state.clone()).collect()
    }

    fn push(&self, id: ConnId, message: Utf8Bytes) {
        let overflow = self.conns.get(&id).is_some_and(|c| c.outbox.try_send(message).is_err());
        if overflow {
            counter!("ws_dropped_slow_total").increment(1);
            self.conns.remove(&id);
        }
    }

    pub fn send(&self, id: ConnId, event: &ServerEvent) {
        if let Some(message) = encode(event) {
            self.push(id, message);
        }
    }

    /// Serialises once for all receivers.
    pub fn broadcast(&self, event: &ServerEvent) {
        let Some(message) = encode(event) else { return };
        self.conns.retain(|_, c| {
            let keep = c.outbox.try_send(message.clone()).is_ok();
            if !keep {
                counter!("ws_dropped_slow_total").increment(1);
            }
            keep
        });
    }

    pub async fn join_voice(
        &self,
        conn: ConnId,
        user: UserId,
        channel_id: ChannelId,
        offer: String,
        tracks: BTreeMap<String, TrackSpec>,
    ) {
        self.leave_voice(user, |_| true);
        let sent: Vec<_> = tracks.values().cloned().collect();
        if !TrackSpec::all_valid(&sent) {
            return self.send(
                conn,
                &ServerEvent::Error { message: "invalid tracks".into(), code: Some(ErrorCode::InvalidTracks) },
            );
        }
        let session = self.next_id.fetch_add(1, Ordering::Relaxed);
        let answer = match self.sfu.join(session, user, channel_id, offer, tracks).await {
            Ok(answer) => answer,
            Err(e) => return self.send(conn, &ServerEvent::Error { message: e.to_string(), code: None }),
        };
        let state = VoiceState { user_id: user, channel_id, muted: false, deafened: false, tracks: sent };
        let ticket =
            self.turn.as_ref().and_then(|t| Some(t.users.admit(session.to_string(), sleep_auth::new_token().ok()?)));
        let turn = self.turn.as_ref().zip(ticket.as_ref()).map(|(turn, ticket)| Turn {
            addresses: turn.addresses.clone(),
            username: ticket.username.clone(),
            password: ticket.password.clone(),
        });
        // Another device of this user may have joined during the await.
        if let Some(old) = self.voice.insert(user, Voice { session, conn, state: state.clone(), _ticket: ticket }) {
            self.sfu.leave(old.session);
            self.send(
                old.conn,
                &ServerEvent::VoiceClosed {
                    session: old.session,
                    reason: "joined elsewhere".into(),
                    code: Some(VoiceCloseReason::JoinedElsewhere),
                },
            );
        }
        self.send(conn, &ServerEvent::VoiceJoined { session, channel_id, answer, turn });
        self.broadcast(&ServerEvent::VoiceUpdated { state });
    }

    fn leave_voice(&self, user: UserId, condition: impl Fn(&Voice) -> bool) -> Option<ConnId> {
        let (_, v) = self.voice.remove_if(&user, |_, v| condition(v))?;
        self.sfu.leave(v.session);
        self.broadcast(&ServerEvent::VoiceLeft { user_id: user });
        Some(v.conn)
    }

    pub fn leave_voice_on(&self, conn: ConnId, user: UserId) {
        self.leave_voice(user, |v| v.conn == conn);
    }

    pub fn update_voice(&self, conn: ConnId, user: UserId, muted: bool, deafened: bool) {
        let state = self.voice.get_mut(&user).filter(|v| v.conn == conn).map(|mut v| {
            (v.state.muted, v.state.deafened) = (muted, deafened);
            v.state.clone()
        });
        if let Some(state) = state {
            self.broadcast(&ServerEvent::VoiceUpdated { state });
        }
    }

    pub fn voice_answer(&self, user: UserId, session: SessionId, sdp: String) {
        if self.voice.get(&user).is_some_and(|v| v.session == session) {
            self.sfu.answer(session, sdp);
        }
    }

    pub fn publish(&self, conn: ConnId, user: UserId, tracks: Vec<TrackSpec>) {
        if !TrackSpec::all_valid(&tracks) {
            return self.send(
                conn,
                &ServerEvent::Error { message: "invalid tracks".into(), code: Some(ErrorCode::InvalidTracks) },
            );
        }
        let state = self.voice.get_mut(&user).filter(|v| v.conn == conn).map(|mut v| {
            // First, so that whoever hears of a track can subscribe to it.
            self.sfu.publish(v.session, tracks.clone());
            v.state.tracks = tracks;
            v.state.clone()
        });
        if let Some(state) = state {
            self.broadcast(&ServerEvent::VoiceUpdated { state });
        }
    }

    pub fn subscribe(&self, conn: ConnId, user: UserId, tracks: Vec<Track>) {
        if let Some(v) = self.voice.get(&user).filter(|v| v.conn == conn) {
            self.sfu.subscribe(v.session, tracks);
        }
    }

    /// Ends every session in a channel that is being deleted.
    pub fn clear_channel(&self, channel: ChannelId) {
        let inside: Vec<_> =
            self.voice.iter().filter(|v| v.state.channel_id == channel).map(|v| (*v.key(), v.session)).collect();
        for (user, session) in inside {
            if let Some(conn) = self.leave_voice(user, |v| v.session == session) {
                self.send(
                    conn,
                    &ServerEvent::VoiceClosed {
                        session,
                        reason: "channel deleted".into(),
                        code: Some(VoiceCloseReason::ChannelDeleted),
                    },
                );
            }
        }
    }
}

pub async fn relay_sfu_events(app: Shared, mut events: mpsc::UnboundedReceiver<SfuEvent>) {
    let hub = &Arc::clone(&app).hub;
    while let Some(event) = events.recv().await {
        match event {
            SfuEvent::Offer { session, user, sdp, tracks } => {
                let conn = hub.voice.get(&user).filter(|v| v.session == session).map(|v| v.conn);
                if let Some(conn) = conn {
                    hub.send(conn, &ServerEvent::VoiceOffer { session, offer: sdp, tracks });
                }
            }
            SfuEvent::Paused { session, user, track, paused } => {
                let conn = hub.voice.get(&user).filter(|v| v.session == session).map(|v| v.conn);
                if let Some(conn) = conn {
                    hub.send(conn, &ServerEvent::TrackPaused { track, paused });
                }
            }
            SfuEvent::Closed { session, user, reason } => {
                if let Some(conn) = hub.leave_voice(user, |v| v.session == session) {
                    hub.send(conn, &ServerEvent::VoiceClosed { session, reason: reason.into(), code: None });
                }
            }
        }
    }
}
