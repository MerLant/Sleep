//! What is going on, as far as the client knows. Pure state: updates in, no I/O.

use std::collections::{HashMap, HashSet};

use sleep_protocol::*;

use crate::backend::{HistoryRequest, Update};

#[derive(Default)]
enum Page {
    #[default]
    Initial,
    Loading {
        id: u64,
        // Changes received after the server may have taken its snapshot.
        changes: HashMap<MessageId, Option<Message>>,
    },
    More(MessageId),
    Complete,
}

#[derive(Default)]
pub struct History {
    pub messages: Vec<Message>,
    page: Page,
}

impl History {
    pub fn loaded(&self) -> bool {
        matches!(self.page, Page::More(_) | Page::Complete)
    }

    pub fn request(&mut self, older: bool) -> Option<(u64, Option<MessageId>)> {
        let before = match self.page {
            Page::Initial if !older => None,
            Page::More(id) if older => Some(id),
            _ => return None,
        };
        // A reconnect can start another request for the same channel and cursor.
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        self.page = Page::Loading { id, changes: HashMap::new() };
        Some((id, before))
    }

    fn insert(&mut self, message: Message) {
        if let Err(at) = self.messages.binary_search_by_key(&message.id, |m| m.id) {
            self.messages.insert(at, message);
        }
    }

    fn change(&mut self, id: MessageId, message: Option<Message>) {
        if let Page::Loading { changes, .. } = &mut self.page {
            changes.insert(id, message.clone());
        }
        if let Ok(at) = self.messages.binary_search_by_key(&id, |m| m.id) {
            match message {
                Some(m) => self.messages[at] = m,
                None => {
                    self.messages.remove(at);
                }
            }
        }
    }

    pub fn finish(&mut self, id: u64, before: Option<MessageId>, page: Option<Vec<Message>>) {
        let Page::Loading { id: pending, changes } = &mut self.page else { return };
        if *pending != id {
            return;
        }
        let Some(page) = page else {
            self.page = before.map_or(Page::Initial, Page::More);
            return;
        };
        let next = if page.len() < MESSAGE_PAGE as usize { Page::Complete } else { Page::More(page[0].id) };
        let mut changes = std::mem::take(changes);
        self.page = next;
        // Stable sort keeps the live copy of any message also in the snapshot.
        self.messages.extend(page.into_iter().filter_map(|m| changes.remove(&m.id).unwrap_or(Some(m))));
        self.messages.sort_by_key(|m| m.id);
        self.messages.dedup_by_key(|m| m.id);
    }
}

/// The room we are in or joining.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    pub channel: ChannelId,
    /// Others can hear us.
    pub connected: bool,
}

#[derive(Default)]
pub struct Model {
    /// There is a connection to the server.
    pub reachable: bool,
    pub room: Option<Room>,
    /// Of ourselves. Stays when we sign out.
    pub muted: bool,
    pub deafened: bool,
    pub me: Option<UserId>,
    pub users: HashMap<UserId, User>,
    pub channels: Vec<Channel>,
    pub online: HashSet<UserId>,
    pub voice: HashMap<UserId, VoiceState>,
    /// Those in voice, in the order they came to their rooms.
    arrived: Vec<UserId>,
    pub histories: HashMap<ChannelId, History>,
    pub speaking: HashSet<UserId>,
    pub unread: HashSet<ChannelId>,
}

impl Model {
    pub fn my_role(&self) -> Role {
        self.me.and_then(|id| self.users.get(&id)).map_or(Role::Member, |u| u.role)
    }

    pub fn name(&self, id: UserId) -> &str {
        self.users.get(&id).map_or("…", |u| &u.display_name)
    }

    pub fn channel(&self, id: ChannelId) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }

    /// Participants of a voice channel, the latest to come at the end.
    pub fn participants(&self, id: ChannelId) -> Vec<VoiceState> {
        self.arrived.iter().filter_map(|u| self.voice.get(u)).filter(|v| v.channel_id == id).cloned().collect()
    }

    /// Online members first, then alphabetical.
    pub fn members(&self) -> Vec<&User> {
        let mut list: Vec<_> = self.users.values().collect();
        list.sort_by_cached_key(|u| (!self.online.contains(&u.id), u.display_name.to_lowercase(), u.id));
        list
    }

    pub fn messages(&self, channel: ChannelId) -> &[Message] {
        self.histories.get(&channel).map_or(&[], |h| &h.messages)
    }

    fn put_channel(&mut self, channel: Channel) {
        self.channels.retain(|c| c.id != channel.id);
        self.channels.push(channel);
        self.channels.sort_by_key(|c| (c.position, c.id));
    }

    pub fn in_room(&self, channel: ChannelId) -> bool {
        self.room.is_some_and(|r| r.channel == channel)
    }

    /// Has to see every update, in order.
    pub fn update(&mut self, update: &Update) {
        match update {
            Update::SignedOut(_) => {
                *self = Self { muted: self.muted, deafened: self.deafened, ..Self::default() };
            }
            Update::Online(online) => self.reachable = *online,
            Update::Server(event) => self.apply(event.clone()),
            // The WebSocket may have delivered the channel (or a rename) first.
            Update::Created(channel) if self.channel(channel.id).is_none() => self.put_channel(channel.clone()),
            Update::History(HistoryRequest { id, channel, before }, page) => {
                if let Some(history) = self.histories.get_mut(channel) {
                    history.finish(*id, *before, page.clone());
                }
            }
            Update::Voice(channel) => {
                self.room = channel.map(|channel| Room { channel, connected: false });
                self.speaking.clear();
            }
            Update::VoiceConnected => {
                if let Some(room) = &mut self.room {
                    room.connected = true;
                }
            }
            Update::Muted { muted, deafened } => (self.muted, self.deafened) = (*muted, *deafened),
            Update::Speaking { user, speaking: true } => {
                self.speaking.insert(*user);
            }
            Update::Speaking { user, speaking: false } => {
                self.speaking.remove(user);
            }
            _ => {}
        }
    }

    /// Every event may arrive twice (snapshot plus queued changes), so all
    /// updates are idempotent.
    fn apply(&mut self, event: ServerEvent) {
        match event {
            ServerEvent::Ready { me, users, channels, online, voice, .. } => {
                self.me = Some(me);
                self.users = users.into_iter().map(|u| (u.id, u)).collect();
                self.unread.retain(|id| channels.iter().any(|c| c.id == *id));
                self.channels = channels;
                self.online = online.into_iter().collect();
                self.arrived = voice.iter().map(|v| v.user_id).collect();
                // The server does not say who came first.
                self.arrived.sort();
                self.voice = voice.into_iter().map(|v| (v.user_id, v)).collect();
                self.speaking.clear();
                // Messages may have been missed while offline: load anew.
                self.histories.clear();
            }
            ServerEvent::UserUpdated { user } => {
                self.users.insert(user.id, user);
            }
            ServerEvent::Presence { user_id, online: true } => {
                self.online.insert(user_id);
            }
            ServerEvent::Presence { user_id, online: false } => {
                self.online.remove(&user_id);
            }
            ServerEvent::ChannelCreated { channel } | ServerEvent::ChannelUpdated { channel } => {
                self.put_channel(channel)
            }
            ServerEvent::ChannelDeleted { channel_id } => {
                self.channels.retain(|c| c.id != channel_id);
                self.histories.remove(&channel_id);
                self.unread.remove(&channel_id);
            }
            ServerEvent::MessageCreated { message } => {
                if Some(message.author_id) != self.me {
                    self.unread.insert(message.channel_id);
                }
                if let Some(h) = self.histories.get_mut(&message.channel_id) {
                    h.insert(message);
                }
            }
            ServerEvent::MessageUpdated { message } => {
                if let Some(h) = self.histories.get_mut(&message.channel_id) {
                    h.change(message.id, Some(message));
                }
            }
            ServerEvent::MessageDeleted { channel_id, message_id } => {
                if let Some(h) = self.histories.get_mut(&channel_id) {
                    h.change(message_id, None);
                }
            }
            ServerEvent::VoiceUpdated { state } => {
                let (user, channel) = (state.user_id, state.channel_id);
                let before = self.voice.insert(user, state);
                if before.is_none_or(|b| b.channel_id != channel) {
                    self.arrived.retain(|u| *u != user);
                    self.arrived.push(user);
                }
            }
            ServerEvent::VoiceLeft { user_id } => {
                self.voice.remove(&user_id);
                self.arrived.retain(|u| *u != user_id);
                self.speaking.remove(&user_id);
            }
            // Handled by the backend, or transient.
            ServerEvent::Typing { .. }
            | ServerEvent::VoiceJoined { .. }
            | ServerEvent::TrackPaused { .. }
            | ServerEvent::VoiceOffer { .. }
            | ServerEvent::VoiceClosed { .. }
            | ServerEvent::Error { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: i64) -> Message {
        Message {
            id: MessageId(id),
            channel_id: ChannelId(1),
            author_id: UserId(2),
            content: id.to_string(),
            created_at: 0,
            edited_at: None,
        }
    }

    #[test]
    fn history_and_live_messages_merge_without_duplicates() {
        let mut m = Model { me: Some(UserId(1)), ..Model::default() };
        let (id, before) = m.histories.entry(ChannelId(1)).or_default().request(false).unwrap();
        m.apply(ServerEvent::MessageCreated { message: message(3) });
        m.histories.get_mut(&ChannelId(1)).unwrap().finish(id, before, Some(vec![message(1), message(2), message(3)]));
        m.apply(ServerEvent::MessageCreated { message: message(3) });
        let h = &m.histories[&ChannelId(1)];
        assert_eq!(h.messages.iter().map(|m| m.id.0).collect::<Vec<_>>(), [1, 2, 3]);
        assert!(matches!(h.page, Page::Complete) && m.unread.contains(&ChannelId(1)));
        m.apply(ServerEvent::MessageDeleted { channel_id: ChannelId(1), message_id: MessageId(2) });
        assert_eq!(m.histories[&ChannelId(1)].messages.len(), 2);
    }

    #[test]
    fn late_pages_cannot_undo_live_changes_or_replace_a_new_request() {
        let mut h = History::default();
        let (old, _) = h.request(false).unwrap();
        h = History::default();
        let (id, before) = h.request(false).unwrap();
        h.finish(old, None, Some(vec![message(7)]));
        assert!(h.request(false).is_none());
        let edited = Message { content: "edited".into(), ..message(2) };
        h.change(MessageId(1), None);
        h.change(MessageId(2), Some(edited.clone()));
        h.finish(id, before, Some((1..=MESSAGE_PAGE as i64).map(message).collect()));
        assert_eq!(h.messages[0], edited);
        assert_eq!(h.messages.len(), MESSAGE_PAGE as usize - 1);
        let (id, before) = h.request(true).unwrap();
        assert_eq!(before, Some(MessageId(1)));
        h.finish(id, before, None);
        assert_eq!(h.request(true).unwrap().1, before);
    }

    #[test]
    fn signing_out_forgets_all_but_the_switches() {
        let mut m = Model::default();
        m.update(&Update::Online(true));
        m.update(&Update::Muted { muted: true, deafened: false });
        m.update(&Update::Voice(Some(ChannelId(1))));
        assert!(m.in_room(ChannelId(1)) && !m.room.unwrap().connected);
        m.update(&Update::VoiceConnected);
        m.update(&Update::Speaking { user: UserId(2), speaking: true });
        assert!(m.room.unwrap().connected && m.speaking.contains(&UserId(2)));
        // Another room is a new connection.
        m.update(&Update::Voice(Some(ChannelId(2))));
        assert!(!m.room.unwrap().connected && m.speaking.is_empty());
        m.update(&Update::SignedOut(None));
        assert!(m.muted && !m.reachable && m.room.is_none());
    }

    #[test]
    fn newcomers_stand_at_the_end() {
        let state = |user, channel, muted| VoiceState {
            user_id: UserId(user),
            channel_id: ChannelId(channel),
            muted,
            deafened: false,
            tracks: vec![],
        };
        let mut m = Model::default();
        for (user, channel, muted) in [(3, 1, false), (1, 1, false), (3, 1, true), (2, 2, false), (2, 1, false)] {
            m.apply(ServerEvent::VoiceUpdated { state: state(user, channel, muted) });
        }
        let ids = |m: &Model| m.participants(ChannelId(1)).iter().map(|v| v.user_id.0).collect::<Vec<_>>();
        assert_eq!(ids(&m), [3, 1, 2]);
        m.apply(ServerEvent::VoiceUpdated { state: state(3, 2, false) });
        m.apply(ServerEvent::VoiceUpdated { state: state(3, 1, false) });
        assert_eq!(ids(&m), [1, 2, 3]);
    }
}
