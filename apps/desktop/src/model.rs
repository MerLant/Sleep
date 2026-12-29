//! What the UI shows. Pure state: server events in, no I/O.

use std::collections::{HashMap, HashSet};

use sleep_protocol::*;

#[derive(Default)]
pub struct History {
    pub messages: Vec<Message>,
    /// The oldest message of the channel is loaded.
    pub complete: bool,
    pub loading: bool,
    pub loaded: bool,
}

#[derive(Default)]
pub struct Model {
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
    /// Another one whenever messages may have changed.
    pub revision: u64,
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
        self.arrived.iter().filter_map(|u| self.voice.get(u)).filter(|v| v.channel_id == id).copied().collect()
    }

    /// Online members first, then alphabetical.
    pub fn members(&self) -> Vec<&User> {
        let mut list: Vec<_> = self.users.values().collect();
        list.sort_by_key(|u| (!self.online.contains(&u.id), u.display_name.to_lowercase(), u.id));
        list
    }

    fn put_channel(&mut self, channel: Channel) {
        self.channels.retain(|c| c.id != channel.id);
        self.channels.push(channel);
        self.channels.sort_by_key(|c| (c.position, c.id));
    }

    /// Every event may arrive twice (snapshot plus queued changes), so all
    /// updates are idempotent.
    pub fn apply(&mut self, event: ServerEvent) {
        self.revision += 1;
        match event {
            ServerEvent::Ready { me, users, channels, online, voice, .. } => {
                self.me = Some(me);
                self.users = users.into_iter().map(|u| (u.id, u)).collect();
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
                // Without a loaded history the message arrives with the first page.
                if let Some(h) = self.histories.get_mut(&message.channel_id)
                    && let Err(at) = h.messages.binary_search_by_key(&message.id, |m| m.id)
                {
                    h.messages.insert(at, message);
                }
            }
            ServerEvent::MessageUpdated { message } => {
                if let Some(h) = self.histories.get_mut(&message.channel_id)
                    && let Ok(at) = h.messages.binary_search_by_key(&message.id, |m| m.id)
                {
                    h.messages[at] = message;
                }
            }
            ServerEvent::MessageDeleted { channel_id, message_id } => {
                if let Some(h) = self.histories.get_mut(&channel_id) {
                    h.messages.retain(|m| m.id != message_id);
                }
            }
            ServerEvent::VoiceUpdated { state } => {
                let before = self.voice.insert(state.user_id, state);
                if before.is_none_or(|b| b.channel_id != state.channel_id) {
                    self.arrived.retain(|u| *u != state.user_id);
                    self.arrived.push(state.user_id);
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
            | ServerEvent::WatchPaused { .. }
            | ServerEvent::VoiceOffer { .. }
            | ServerEvent::VoiceClosed { .. }
            | ServerEvent::Error { .. } => {}
        }
    }

    /// Merges a page of older (or the newest) messages.
    pub fn add_history(&mut self, channel: ChannelId, page: Vec<Message>) {
        self.revision += 1;
        let h = self.histories.entry(channel).or_default();
        h.loading = false;
        h.loaded = true;
        h.complete |= page.len() < MESSAGE_PAGE as usize;
        for m in page {
            if let Err(at) = h.messages.binary_search_by_key(&m.id, |m| m.id) {
                h.messages.insert(at, m);
            }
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
        m.histories.insert(ChannelId(1), History::default());
        m.apply(ServerEvent::MessageCreated { message: message(3) });
        m.add_history(ChannelId(1), vec![message(1), message(2), message(3)]);
        m.apply(ServerEvent::MessageCreated { message: message(3) });
        let h = &m.histories[&ChannelId(1)];
        assert_eq!(h.messages.iter().map(|m| m.id.0).collect::<Vec<_>>(), [1, 2, 3]);
        assert!(h.complete && m.unread.contains(&ChannelId(1)));
        m.apply(ServerEvent::MessageDeleted { channel_id: ChannelId(1), message_id: MessageId(2) });
        assert_eq!(m.histories[&ChannelId(1)].messages.len(), 2);
    }

    #[test]
    fn newcomers_stand_at_the_end() {
        let state = |user, channel, muted| VoiceState {
            user_id: UserId(user),
            channel_id: ChannelId(channel),
            muted,
            deafened: false,
            sharing: false,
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
