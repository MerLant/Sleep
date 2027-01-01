//! What the client knows after what has happened.

use sleep_client::backend::HistoryRequest;
use sleep_client::{Model, Update};
use sleep_protocol::*;

fn happens(model: &mut Model, event: ServerEvent) {
    model.update(&Update::Server(event));
}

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
    let mut m = Model::default();
    m.me = Some(UserId(1));
    let (id, before) = m.histories.entry(ChannelId(1)).or_default().request(false).unwrap();
    happens(&mut m, ServerEvent::MessageCreated { message: message(3) });
    m.histories.get_mut(&ChannelId(1)).unwrap().finish(id, before, Some(vec![message(1), message(2), message(3)]));
    happens(&mut m, ServerEvent::MessageCreated { message: message(3) });
    let h = &m.histories[&ChannelId(1)];
    assert_eq!(h.messages.iter().map(|m| m.id.0).collect::<Vec<_>>(), [1, 2, 3]);
    assert!(h.loaded() && m.unread.contains(&ChannelId(1)));
    // There is nothing before them.
    assert!(m.histories.get_mut(&ChannelId(1)).unwrap().request(true).is_none());
    happens(&mut m, ServerEvent::MessageDeleted { channel_id: ChannelId(1), message_id: MessageId(2) });
    assert_eq!(m.histories[&ChannelId(1)].messages.len(), 2);
}

#[test]
fn late_pages_cannot_undo_live_changes_or_replace_a_new_request() {
    let topic = ChannelId(1);
    let mut m = Model::default();
    let (old, _) = m.histories.entry(topic).or_default().request(false).unwrap();
    // As after a reconnect.
    m.histories.clear();
    let (id, before) = m.histories.entry(topic).or_default().request(false).unwrap();
    let page =
        |id, before, page: Option<Vec<Message>>| Update::History(HistoryRequest { id, channel: topic, before }, page);
    m.update(&page(old, None, Some(vec![message(7)])));
    assert!(!m.histories[&topic].loaded() && m.messages(topic).is_empty());
    let edited = Message { content: "edited".into(), ..message(2) };
    happens(&mut m, ServerEvent::MessageDeleted { channel_id: topic, message_id: MessageId(1) });
    happens(&mut m, ServerEvent::MessageUpdated { message: edited.clone() });
    m.update(&page(id, before, Some((1..=MESSAGE_PAGE as i64).map(message).collect())));
    assert_eq!(m.messages(topic)[0], edited);
    assert_eq!(m.messages(topic).len(), MESSAGE_PAGE as usize - 1);
    // A page that did not come is asked for again.
    let (id, before) = m.histories.get_mut(&topic).unwrap().request(true).unwrap();
    assert_eq!(before, Some(MessageId(1)));
    m.update(&page(id, before, None));
    assert_eq!(m.histories.get_mut(&topic).unwrap().request(true).unwrap().1, before);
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
        happens(&mut m, ServerEvent::VoiceUpdated { state: state(user, channel, muted) });
    }
    let ids = |m: &Model| m.participants(ChannelId(1)).iter().map(|v| v.user_id.0).collect::<Vec<_>>();
    assert_eq!(ids(&m), [3, 1, 2]);
    happens(&mut m, ServerEvent::VoiceUpdated { state: state(3, 2, false) });
    happens(&mut m, ServerEvent::VoiceUpdated { state: state(3, 1, false) });
    assert_eq!(ids(&m), [1, 2, 3]);
}
