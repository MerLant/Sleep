//! What plugins see of the client, and what they can do, without a window or a server.

use std::path::Path;
use std::time::Duration;

use sleep_client::settings::Settings;
use sleep_client::{Client, Fixed, Incoming, Seen, Update};
use sleep_plugin::export::Exports;
use sleep_plugin::stream::{self, Publish};
use sleep_plugin::ui::{Input, Part, Region, text};
use sleep_plugin::{Client as Api, Open, Plugin as Draws, state};
use sleep_plugin_host::loader::Plugin;
use sleep_protocol::*;
use tokio::sync::mpsc::UnboundedReceiver;

fn picture(name: &str) -> TrackSpec {
    TrackSpec { group: None, name: name.into(), codec: Codec::H264, on_request: true, note: "note".into() }
}

/// What everybody has, and these streams.
fn own_tracks(streams: impl Iterator<Item = TrackSpec>) -> Vec<TrackSpec> {
    let sound = |name: &str, on_request| TrackSpec { codec: Codec::Opus, on_request, ..picture(name) };
    [sound("out", false), sound("out-2", true)].into_iter().chain(streams).collect()
}

/// Shows what it knows, and does what its input says.
struct Test(Api, Option<stream::Outgoing>);
impl Draws for Test {
    fn view(&mut self) -> Vec<Part> {
        let s = self.0.state();
        let said = s.messages.last().map(|m| m.text.clone());
        vec![Part::after(Region::Strip, text(format!("{:?} {said:?} {}", s.me, s.streaming)))]
    }
    fn input(&mut self, id: &str, _: Input) {
        let pub_spec = |note: String| Publish {
            room: 2,
            name: String::new(),
            codec: stream::Codec::H264,
            on_request: true,
            group: None,
            note,
            confirm_leave: Some("stop".into()),
        };
        match id {
            "stream" => self.1 = Some(self.0.stream().publish(pub_spec(String::new()))),
            "wordy" => self.1 = Some(self.0.stream().publish(pub_spec("x".repeat(2000)))),
            "end" => self.1 = None,
            "notify" => self.0.ui().notify("привет"),
            _ => panic!("expected in this test"),
        }
    }
}

/// There is no server: the updates are ours, but those of the plugin.
fn start(open: Open) -> (Client, UnboundedReceiver<Incoming>) {
    let settings = Settings { server: String::new(), plugins: vec!["test".into()], ..Settings::default() };
    let storage = Fixed { token: String::new(), files: "files".into() };
    let (mut client, updates) = Client::start(settings, storage).unwrap();
    client.start_plugin(Plugin::new(Path::new("/plugins/test"), Exports::new(open)).unwrap());
    (client, updates)
}

async fn until(
    client: &mut Client,
    updates: &mut UnboundedReceiver<Incoming>,
    seen: &Seen,
    done: impl Fn(&Client, &Option<Update>) -> bool,
) {
    let wait = async {
        loop {
            client.tell_plugins(seen);
            client.plugins.drawn();
            let left = client.update(updates.recv().await.unwrap());
            if done(client, &left) {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), wait).await.expect("no such update in time");
}

fn label(client: &Client) -> String {
    let view = client.plugins.host("test").and_then(|h| h.views().next());
    view.and_then(|v| v.label()).unwrap_or_default().to_owned()
}

#[tokio::test]
async fn plugins_work_without_a_window() {
    let (mut client, mut updates) = start(|client| Ok(Box::new(Test(client, None))));
    let (c, u) = (&mut client, &mut updates);
    let seen = Seen { topic: Some(ChannelId(1)), ..Seen::default() };
    until(c, u, &seen, |_, left| matches!(left, Some(Update::SignedOut(_)))).await;
    let user = User { id: UserId(7), username: "bot".into(), display_name: "Bot".into(), role: Role::Member };
    let ready = ServerEvent::Ready {
        protocol: PROTOCOL_VERSION,
        me: user.id,
        users: vec![user],
        channels: vec![],
        online: vec![],
        voice: vec![],
    };
    c.update(Update::Server(ready).into());
    until(c, u, &seen, |c, _| label(c) == "Some(7) None false").await;

    let input = |c: &Client, id: &str| c.plugins.host("test").unwrap().input(id, Input::Click);

    // What it is told of messages follows those of the topic.
    c.model.histories.entry(ChannelId(1)).or_default();
    for (id, text) in [(1, "one"), (2, "two")] {
        let (channel_id, author_id) = (ChannelId(1), UserId(7));
        let message =
            Message { id: MessageId(id), channel_id, author_id, content: text.into(), created_at: 0, edited_at: None };
        c.update(Update::Server(ServerEvent::MessageCreated { message }).into());
        until(c, u, &seen, |c, _| label(c).contains(text)).await;
    }

    // What concerns the UI is left to the program.
    input(c, "notify");
    let notified = |left: &Option<Update>| matches!(left, Some(Update::PluginUi("test", sleep_plugin::ui::Action::Notify(t))) if t == "привет");
    until(c, u, &seen, |_, left| notified(left)).await;

    // Nothing is streamed but in the room it was meant for.
    input(c, "stream");
    input(c, "notify");
    until(c, u, &seen, |_, left| notified(left)).await;
    assert!(!c.plugins.streaming());
    c.update(Update::Voice(Some(ChannelId(2))).into());
    c.update(Update::VoiceConnected.into());
    input(c, "wordy");
    input(c, "notify");
    until(c, u, &seen, |_, left| notified(left)).await;
    assert!(!c.plugins.streaming());
    input(c, "stream");
    until(c, u, &seen, |c, _| label(c).ends_with("true")).await;
    assert_eq!(c.plugins.confirm_leave(), Some("stop"));
    input(c, "end");
    until(c, u, &seen, |c, _| !c.plugins.streaming()).await;
    assert_eq!(c.plugins.confirm_leave(), None);
    input(c, "stream");
    until(c, u, &seen, |c, _| c.plugins.streaming()).await;

    // It fails: it is gone, and so is its stream.
    input(c, "panic");
    until(c, u, &seen, |c, _| c.plugins.host("test").is_none()).await;
    assert!(!c.plugins.streaming());
    until(c, u, &seen, |_, left| matches!(left, Some(Update::Notice(t)) if t.contains("stopped"))).await;
}

/// Gets what its input says, and shows whose stream it gets.
struct Watches(Api, Option<stream::Incoming>);
impl Draws for Watches {
    fn view(&mut self) -> Vec<Part> {
        let watching = self.0.state().receiving.first().map(|(user, _)| *user);
        let over = watching.is_none() && self.1.as_ref().is_some_and(stream::Incoming::is_over);
        vec![Part::stage(text(format!("{watching:?} {over}")))]
    }
    fn input(&mut self, id: &str, _: Input) {
        self.1 = None;
        if let Ok(user) = id.parse() {
            let client = self.0.clone();
            self.1 = Some(self.0.stream().receive(user, "1", move |_| client.ui().redraw()));
        }
    }
}

#[tokio::test]
async fn a_stream_is_received_while_it_is_shared_and_the_plugin_runs() {
    let (mut client, mut updates) = start(|client| Ok(Box::new(Watches(client, None))));
    let (c, u) = (&mut client, &mut updates);
    let seen = Seen::default();
    until(c, u, &seen, |_, left| matches!(left, Some(Update::SignedOut(_)))).await;
    let (ann, bob, room) = (UserId(1), UserId(2), ChannelId(1));
    let ready = ServerEvent::Ready {
        protocol: PROTOCOL_VERSION,
        me: UserId(3),
        users: vec![],
        channels: vec![],
        online: vec![],
        voice: vec![],
    };
    c.update(Update::Server(ready).into());
    let shares = |user_id, sharing: bool| {
        let tracks = own_tracks(sharing.then(|| picture("1")).into_iter());
        let state = VoiceState { user_id, channel_id: room, muted: false, deafened: false, tracks };
        Incoming::from(Update::Server(ServerEvent::VoiceUpdated { state }))
    };
    c.update(Update::Voice(Some(room)).into());
    c.update(Update::VoiceConnected.into());
    c.update(shares(ann, true));
    let input = |c: &Client, id: &str| c.plugins.host("test").unwrap().input(id, Input::Click);
    let shown = |c: &Client| c.plugins.stage().and_then(|(_, v)| v.label()).unwrap_or_default().to_owned();

    input(c, "1");
    until(c, u, &seen, |c, _| shown(c) == "Some(1) false").await;
    // Somebody who shares nothing: it ends at once.
    input(c, "2");
    until(c, u, &seen, |c, _| shown(c) == "None true").await;
    input(c, "1");
    c.update(shares(bob, true));
    until(c, u, &seen, |c, _| shown(c) == "Some(1) false").await;
    c.update(shares(bob, false));
    input(c, "nothing else");
    c.update(shares(ann, true));
    until(c, u, &seen, |c, _| shown(c) == "None false").await;
    input(c, "1");
    until(c, u, &seen, |c, _| shown(c) == "Some(1) false").await;
    // They stop.
    c.update(shares(ann, false));
    until(c, u, &seen, |c, _| shown(c) == "None true").await;

    // The plugin leaves, or is switched off.
    c.update(shares(ann, true));
    input(c, "1");
    until(c, u, &seen, |c, _| shown(c) == "Some(1) false").await;
    input(c, "nobody");
    until(c, u, &seen, |c, _| shown(c) == "None false").await;
    input(c, "1");
    until(c, u, &seen, |c, _| shown(c) == "Some(1) false").await;
    c.switch_off("test");
    assert!(c.plugins.stage().is_none());
}

/// Shows what tracks the first person publishes.
struct Sees(Api);
impl Draws for Sees {
    fn view(&mut self) -> Vec<Part> {
        let state = self.0.state();
        let tracks = state.people.first().and_then(|p| p.voice.as_ref()).map(|v| &v.tracks);
        vec![Part::stage(text(format!("{tracks:?}")))]
    }
}

#[tokio::test]
async fn plugins_see_all_tracks() {
    let (mut client, mut updates) = start(|client| Ok(Box::new(Sees(client))));
    let (c, u) = (&mut client, &mut updates);
    let seen = Seen::default();
    until(c, u, &seen, |_, left| matches!(left, Some(Update::SignedOut(_)))).await;
    let codecs = [
        (Codec::Opus, stream::Codec::Opus),
        (Codec::H264, stream::Codec::H264),
        (Codec::H265, stream::Codec::H265),
        (Codec::H266, stream::Codec::H266),
        (Codec::Vp8, stream::Codec::Vp8),
        (Codec::Vp9, stream::Codec::Vp9),
        (Codec::Av1, stream::Codec::Av1),
    ];
    let specs: Vec<_> = codecs
        .iter()
        .enumerate()
        .map(|(i, &(codec, _))| TrackSpec { codec, on_request: codec.is_video(), ..picture(&i.to_string()) })
        .collect();
    let expected: Vec<_> = codecs
        .iter()
        .enumerate()
        .map(|(i, &(_, codec))| state::Track {
            name: i.to_string(),
            codec,
            on_request: codec.is_video(),
            group: None,
            note: "note".into(),
        })
        .collect();
    let user = User { id: UserId(1), username: "ann".into(), display_name: "Ann".into(), role: Role::Member };
    let voice = VoiceState { user_id: user.id, channel_id: ChannelId(1), muted: false, deafened: false, tracks: specs };
    let ready = ServerEvent::Ready {
        protocol: PROTOCOL_VERSION,
        me: user.id,
        users: vec![user],
        channels: vec![],
        online: vec![],
        voice: vec![voice],
    };
    c.update(Update::Server(ready).into());
    let expected = format!("{:?}", Some(expected));
    until(c, u, &seen, |c, _| c.plugins.stage().and_then(|(_, v)| v.label()) == Some(&expected)).await;
}

#[test]
fn a_client_may_move_to_another_thread() {
    fn sent<T: Send>() {}
    sent::<Client>();
}
