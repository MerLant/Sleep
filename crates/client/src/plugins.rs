//! The plugins that are switched on: what they are told, and what they want. Everything but
//! drawing is done here; that is for the program, if it has a window.

use std::sync::Arc;

use sleep_media_audio::Extension;
use sleep_media_audio::graph::Graph;
use sleep_plugin::stream::Content;
use sleep_plugin::ui::View;
use sleep_plugin::{Action, sound, state, stream};
use sleep_plugin_host::host::{Event, Host};
use sleep_plugin_host::loader::{Plugin, loaded};
use sleep_plugin_host::nodes;
use sleep_protocol::{ChannelId, ChannelKind, ServerEvent, TrackSpec, User, UserId, VoiceState};

use crate::backend::{Order, Update};
use crate::client::Client;
use crate::codecs;
use crate::model::Model;
use crate::voice::own_tracks;

/// What the user looks at, which only the program knows. A program without a window has
/// nothing to say here.
#[derive(Debug, Clone, Default)]
pub struct Seen {
    pub topic: Option<ChannelId>,
    /// The plugin's folder, and the id of its page.
    pub page: Option<(&'static str, String)>,
    /// No page covers the stage.
    pub stage: bool,
}

struct Running {
    plugin: &'static Plugin,
    host: Host,
}

/// What a plugin sends to the others.
struct Streaming {
    plugin: &'static str,
    /// Of the stream.
    id: u64,
    spec: TrackSpec,
}

/// Somebody's stream that a plugin gets.
struct Receiving {
    plugin: &'static str,
    /// Of the stream.
    id: u64,
    user: UserId,
    stream: u64,
}

/// What this person streams. The number of a stream is the name of its track.
fn streams(state: &VoiceState) -> Vec<state::Stream> {
    let stream = |t: &TrackSpec| {
        let content = codecs::for_plugin(t.codec).map_or(Content::Sound, Content::Picture);
        Some(state::Stream { number: t.name.parse().ok()?, content, note: t.note.clone() })
    };
    let mut streams: Vec<_> = state.tracks.iter().filter(|t| t.on_request).filter_map(stream).collect();
    streams.sort_by_key(|s| s.number);
    streams
}

/// Whether this user has this stream in the room we are in.
fn can_receive(model: &Model, user: UserId, stream: u64) -> bool {
    model.voice.get(&user).is_some_and(|v| streams(v).iter().any(|s| s.number == stream) && model.in_room(v.channel_id))
}

#[derive(Default)]
pub struct Plugins {
    /// In the order in which they were switched on.
    running: Vec<Running>,
    streaming: Vec<Streaming>,
    /// How many there have been: no number is used again.
    streamed: u64,
    /// Every stream is there once.
    receiving: Vec<Receiving>,
    /// Those of the open topic, as plugins get them.
    messages: Option<(ChannelId, Arc<[state::Message]>)>,
}

impl Plugins {
    /// By the names of their folders.
    pub fn hosts(&self) -> impl Iterator<Item = (&'static str, &Host)> {
        self.running.iter().map(|r| (r.plugin.folder.as_str(), &r.host))
    }

    pub fn host(&self, folder: &str) -> Option<&Host> {
        self.hosts().find(|(f, _)| *f == folder).map(|(_, host)| host)
    }

    /// What is in the middle of the window, and the plugin it is from: the one that was
    /// switched on last, if several have something there.
    pub fn stage(&self) -> Option<(&'static str, &Arc<View>)> {
        self.running.iter().rev().find_map(|r| Some((r.plugin.folder.as_str(), r.host.stage()?)))
    }

    /// Whether the others get something from a plugin.
    pub fn streaming(&self) -> bool {
        !self.streaming.is_empty()
    }

    /// To be called when the window is drawn.
    pub fn drawn(&mut self) {
        self.running.iter_mut().for_each(|r| r.host.drawn());
    }

    /// Drops what an update has made obsolete.
    pub(crate) fn forget(&mut self, update: &Update) {
        if matches!(update, Update::Voice(_) | Update::SignedOut(_)) {
            self.streaming.clear();
            self.receiving.clear();
        }
        let anew = matches!(update, Update::SignedOut(_) | Update::Server(ServerEvent::Ready { .. }));
        self.messages.take_if(|(topic, _)| anew || update.messages_of() == Some(*topic));
    }
}

impl Client {
    /// Starts and stops them as the settings say.
    pub(crate) fn sync_plugins(&mut self) {
        let mut old = std::mem::take(&mut self.plugins.running);
        for plugin in loaded(&self.settings().plugins) {
            match old.iter().position(|r| r.plugin.folder == plugin.folder) {
                Some(i) => self.plugins.running.push(old.swap_remove(i)),
                None => self.start_plugin(plugin),
            }
        }
        self.stop_orphaned_streams();
    }

    fn start_plugin(&mut self, plugin: &'static Plugin) {
        match self.storage.plugin_files(&plugin.folder) {
            Ok(files) => {
                let host = Host::start(plugin, files, self.backend.on_plugin(&plugin.folder));
                self.plugins.running.push(Running { plugin, host });
            }
            Err(e) => self.backend.notice(format!("Плагин «{}» не запущен: {e}", plugin.folder)),
        }
    }

    /// Only the plugins have the buttons that stop them.
    fn stop_orphaned_streams(&mut self) {
        let hosts: Vec<_> = self.plugins.hosts().map(|(folder, _)| folder).collect();
        self.stop_streaming(|s| !hosts.contains(&s.plugin));
        self.stop_receiving(|r| !hosts.contains(&r.plugin));
    }

    fn stop_receiving(&mut self, which: impl FnMut(&mut Receiving) -> bool) {
        for Receiving { user, stream, .. } in self.plugins.receiving.extract_if(.., which) {
            self.backend.send(Order::Receive { user, name: stream.to_string(), sink: None });
        }
    }

    /// They or we have left, or they have stopped.
    pub(crate) fn stop_obsolete_receiving(&mut self) {
        let model = &self.model;
        for Receiving { user, stream, .. } in
            self.plugins.receiving.extract_if(.., |r| !can_receive(model, r.user, r.stream))
        {
            self.backend.send(Order::Receive { user, name: stream.to_string(), sink: None });
        }
    }

    fn stop_streaming(&mut self, which: impl FnMut(&mut Streaming) -> bool) {
        for Streaming { spec, .. } in self.plugins.streaming.extract_if(.., which) {
            self.backend.send(Order::Stream { spec, feed: None });
        }
    }

    pub(crate) fn plugin_event(&mut self, folder: &'static str, event: Event) -> Option<Update> {
        // Its last words, after it was switched off.
        let i = self.plugins.running.iter().position(|r| r.plugin.folder == folder)?;
        match event {
            Event::Shown(parts) => {
                self.plugins.running[i].host.show(parts);
                Some(Update::PluginsShown)
            }
            Event::Failed(e) => {
                self.plugins.running.remove(i);
                self.stop_orphaned_streams();
                self.backend.notice(format!("Плагин «{folder}» остановлен: {e}"));
                Some(Update::PluginsShown)
            }
            Event::Action(action) => self.plugin_action(i, action),
        }
    }

    /// The only way for a plugin to change something: one function for each of its doors, but
    /// that to the UI leads to the program.
    fn plugin_action(&mut self, running: usize, action: Action) -> Option<Update> {
        let plugin = self.plugins.running[running].plugin;
        match action {
            Action::Ui(action) => return Some(Update::PluginUi(&plugin.folder, action)),
            Action::Sound(action) => self.sound_action(plugin, action),
            Action::Stream(stream::Action::Start { room, content, note, feed }) => {
                let number = self.plugins.streamed + 1;
                let codec = match content {
                    Content::Picture(codec) => codecs::of_plugin(codec),
                    Content::Sound => sleep_protocol::Codec::Opus,
                };
                let spec = TrackSpec { name: number.to_string(), codec, on_request: true, note };
                let others = self.plugins.streaming.iter().map(|s| s.spec.clone());
                let fits = TrackSpec::all_valid(&own_tracks(others.chain([spec.clone()])));
                // The room it was meant for. Otherwise it ends here, as `feed` is dropped.
                if fits && self.model.room.is_some_and(|r| r.connected && r.channel.0 == room) {
                    self.plugins.streamed = number;
                    self.plugins.streaming.push(Streaming {
                        plugin: &plugin.folder,
                        id: feed.id(),
                        spec: spec.clone(),
                    });
                    self.backend.send(Order::Stream { spec, feed: Some(feed) });
                }
            }
            Action::Stream(stream::Action::End(id)) => {
                self.stop_streaming(|s| (s.plugin, s.id) == (&plugin.folder, id));
            }
            Action::Stream(stream::Action::Receive { user, stream, sink }) => {
                // Otherwise it ends here, as `sink` is dropped.
                let user = UserId(user);
                if self.model.room.is_some_and(|r| r.connected) && can_receive(&self.model, user, stream) {
                    let receiving = &mut self.plugins.receiving;
                    receiving.retain(|r| (r.user, r.stream) != (user, stream));
                    receiving.push(Receiving { plugin: &plugin.folder, id: sink.id(), user, stream });
                    self.backend.send(Order::Receive { user, name: stream.to_string(), sink: Some(sink) });
                }
            }
            Action::Stream(stream::Action::Leave(id)) => {
                self.stop_receiving(|r| (r.plugin, r.id) == (&plugin.folder, id));
            }
        }
        None
    }

    fn sound_action(&mut self, plugin: &'static Plugin, action: sound::Action) {
        let own = |node: &str| Extension::find(node).is_some_and(|e| e.plugin == Some(&plugin.folder));
        match action {
            sound::Action::Offer(kinds) => {
                let create = move |kind, source| nodes::create(plugin, kind, source);
                if let Err(e) = sleep_media_audio::add_nodes(&plugin.folder, kinds, create) {
                    return self.backend.notice(format!("Узлы плагина «{}» не добавлены: {e}", plugin.folder));
                }
                // Those without an input are wired up when they are seen for the first time.
                // Those that are in the graph already can run now.
                self.change_sound(Graph::complete);
            }
            sound::Action::Configure { node, param, value } => {
                if own(&node) {
                    let all = self.settings().sound.nodes.iter().filter(|s| s.kind() == node);
                    let all: Vec<_> = all.map(|s| s.id.clone()).collect();
                    all.iter().for_each(|id| self.set_value(id, &param, value));
                }
            }
            sound::Action::Message { node, message } => {
                if own(&node) {
                    self.backend.send(Order::Message { node, message });
                }
            }
        }
    }

    /// Of the node with this id in the graph.
    pub fn set_value(&mut self, id: &str, param: &str, value: f32) {
        self.change_sound(|graph| {
            let Some(slot) = graph.slot_mut(id) else { return };
            let Some(extension) = slot.extension() else { return };
            let Some(param) = extension.params.iter().find(|p| p.id == param) else { return };
            slot.values.insert(param.id.into(), param.repair(Some(value)));
        });
    }

    /// Tells every plugin what the user sees, if that has changed.
    pub fn tell_plugins(&mut self, seen: &Seen) {
        if self.plugins.running.is_empty() {
            return;
        }
        let everything = self.what_plugins_know(seen);
        let mut all = std::mem::take(&mut self.plugins.running);
        for Running { plugin, host, .. } in &mut all {
            let page = seen.page.as_ref().filter(|(by, _)| *by == plugin.folder).map(|(_, id)| id.clone());
            let streaming = self.plugins.streaming.iter().any(|s| s.plugin == plugin.folder);
            let nodes = self.own_nodes(&plugin.folder);
            host.tell(state::State { page, streaming, nodes, ..everything.clone() });
        }
        self.plugins.running = all;
    }

    fn own_nodes(&self, folder: &str) -> Vec<state::Node> {
        let mut nodes = vec![];
        for slot in &self.settings().sound.nodes {
            let extension = self.settings().usable(slot.kind()).filter(|e| e.plugin == Some(folder));
            let Some(extension) = extension else { continue };
            let ids = extension.params.iter().map(|p| p.id.to_owned());
            let values = ids.zip(extension.values(&slot.values)).collect();
            nodes.push(state::Node { id: slot.kind().to_owned(), on: slot.on, values });
        }
        nodes
    }

    /// The messages of the topic. Made anew only if they, or the topic, have changed.
    fn messages_for_plugins(&mut self, topic: Option<ChannelId>) -> Arc<[state::Message]> {
        let Some(topic) = topic else { return Arc::default() };
        if let Some((_, known)) = self.plugins.messages.as_ref().filter(|(of, _)| *of == topic) {
            return known.clone();
        }
        let messages = self.model.messages(topic).iter();
        let messages = messages.map(|m| state::Message { id: m.id.0, author: m.author_id.0, text: m.content.clone() });
        let messages: Arc<[_]> = messages.collect();
        self.plugins.messages = Some((topic, messages.clone()));
        messages
    }

    fn what_plugins_know(&mut self, seen: &Seen) -> state::State {
        let Some(me) = self.model.me else { return state::State::default() };
        let messages = self.messages_for_plugins(seen.topic);
        let model = &self.model;
        let channels = |kind: ChannelKind| {
            let channels = model.channels.iter().filter(move |c| c.kind == kind);
            channels.map(|c| state::Channel { id: c.id.0, name: c.name.clone() }).collect()
        };
        let person = |user: &User| state::Person {
            id: user.id.0,
            name: user.display_name.clone(),
            online: model.online.contains(&user.id),
            voice: model.voice.get(&user.id).map(|v| state::Voice {
                room: v.channel_id.0,
                speaking: model.speaking.contains(&user.id),
                muted: v.muted,
                deafened: v.deafened,
                streams: streams(v),
            }),
        };
        state::State {
            server: self.settings().server.clone(),
            me: Some(me.0),
            people: model.members().into_iter().map(person).collect(),
            rooms: channels(ChannelKind::Voice),
            topics: channels(ChannelKind::Text),
            room: model.room.map(|r| r.channel.0),
            connected: model.room.is_some_and(|r| r.connected),
            muted: model.muted,
            deafened: model.deafened,
            topic: seen.topic.map(|c| c.0),
            messages,
            receiving: self.plugins.receiving.iter().map(|r| (r.user.0, r.stream)).collect(),
            stage: seen.stage,
            page: None,
            streaming: false,
            nodes: vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use sleep_plugin::export::Exports;
    use sleep_plugin::sound::{Block, Control, Kind, Node, Param};
    use sleep_plugin::ui::{Input, Part, Region, text};
    use sleep_plugin::{Client as Api, Open, Plugin as Draws};
    use sleep_protocol::*;
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::backend::Incoming;
    use crate::settings::Settings;
    use crate::storage::Fixed;

    fn sound(name: &str, note: &str) -> TrackSpec {
        TrackSpec { name: name.into(), codec: Codec::Opus, on_request: true, note: note.into() }
    }

    struct Nothing;
    impl Node for Nothing {
        fn process(&mut self, _: &mut Block<'_>) -> Result<(), String> {
            Ok(())
        }
    }

    /// With an input: one without would be wired up by itself, in other tests as well.
    const NODES: &[Kind] = &[Kind {
        id: "test_pad",
        name: "",
        about: "",
        inputs: sound::MONO,
        outputs: sound::MONO,
        params: &[Param {
            id: "volume",
            name: "",
            initial: 50.0,
            control: Control::Range { min: 0.0, max: 100.0, step: 1.0, unit: "" },
        }],
        create: |_, _| Ok(Box::new(Nothing)),
    }];

    /// Shows what it knows, and does what its input says.
    struct Test(Api, Option<stream::Outgoing>);
    impl Draws for Test {
        fn view(&mut self) -> Vec<Part> {
            let s = self.0.state();
            let volume = s.node("test_pad").map(|n| n.values["volume"]);
            let said = s.messages.last().map(|m| m.text.clone());
            vec![Part::after(Region::Strip, text(format!("{:?} {volume:?} {said:?} {}", s.me, s.streaming)))]
        }
        fn input(&mut self, id: &str, _: Input) {
            match id {
                "volume" => self.0.sound().configure("test_pad", "volume", 70.0),
                "stream" => self.1 = Some(self.0.stream().start(2, Content::Sound, "")),
                "wordy" => self.1 = Some(self.0.stream().start(2, Content::Sound, "x".repeat(2000))),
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
        let (mut client, mut updates) = start(|client| {
            client.sound().offer(NODES);
            Ok(Box::new(Test(client, None)))
        });
        let (c, u) = (&mut client, &mut updates);
        let seen = Seen { topic: Some(ChannelId(1)), ..Seen::default() };
        // Without a server this comes first, and would undo what we pretend below.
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
        c.change_sound(|graph| graph.add("test_pad"));
        c.update(Update::Server(ready).into());
        until(c, u, &seen, |c, _| label(c) == "Some(7) Some(50.0) None false").await;

        let input = |c: &Client, id: &str| c.plugins.host("test").unwrap().input(id, Input::Click);
        input(c, "volume");
        until(c, u, &seen, |c, _| label(c) == "Some(7) Some(70.0) None false").await;

        // What it is told of messages follows those of the topic.
        c.model.histories.entry(ChannelId(1)).or_default();
        for (id, text) in [(1, "one"), (2, "two")] {
            let (channel_id, author_id) = (ChannelId(1), UserId(7));
            let message = Message {
                id: MessageId(id),
                channel_id,
                author_id,
                content: text.into(),
                created_at: 0,
                edited_at: None,
            };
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
        input(c, "end");
        until(c, u, &seen, |c, _| !c.plugins.streaming()).await;
        input(c, "stream");
        until(c, u, &seen, |c, _| c.plugins.streaming()).await;

        // It fails: it is gone, and so is its stream.
        input(c, "panic");
        until(c, u, &seen, |c, _| c.plugins.host("test").is_none()).await;
        assert!(!c.plugins.streaming());
        until(c, u, &seen, |_, left| matches!(left, Some(Update::Notice(t)) if t.contains("остановлен"))).await;
    }

    /// Gets what its input says, and shows whose stream it gets.
    struct Watches(Api, Option<stream::Incoming>);
    impl Draws for Watches {
        fn view(&mut self) -> Vec<Part> {
            let watching = self.0.state().receiving.first().map(|(user, _)| *user);
            // The backend is in no room, so there every stream is over at once.
            let over = watching.is_none() && self.1.as_ref().is_some_and(stream::Incoming::is_over);
            vec![Part::stage(text(format!("{watching:?} {over}")))]
        }
        fn input(&mut self, id: &str, _: Input) {
            self.1 = None;
            if let Ok(user) = id.parse() {
                let client = self.0.clone();
                self.1 = Some(self.0.stream().receive(user, 1, move |_| client.ui().redraw()));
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
            let tracks = own_tracks(sharing.then(|| sound("1", "")).into_iter());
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
        assert!(!c.plugins.receiving.is_empty());
        // They stop.
        c.update(shares(ann, false));
        assert!(c.plugins.receiving.is_empty());

        // The plugin leaves, or is switched off.
        c.update(shares(ann, true));
        input(c, "1");
        until(c, u, &seen, |c, _| !c.plugins.receiving.is_empty()).await;
        input(c, "nobody");
        until(c, u, &seen, |c, _| c.plugins.receiving.is_empty()).await;
        input(c, "1");
        until(c, u, &seen, |c, _| !c.plugins.receiving.is_empty()).await;
        c.switch_off("test");
        assert!(c.plugins.receiving.is_empty() && c.plugins.stage().is_none());
    }

    #[test]
    fn plugins_see_what_a_stream_is() {
        let picture = TrackSpec { codec: Codec::Av1, ..sound("3", "b") };
        let tracks = own_tracks([sound("12", "a"), picture].into_iter());
        let state = VoiceState { user_id: UserId(1), channel_id: ChannelId(1), muted: false, deafened: false, tracks };
        let expected = [(3, Content::Picture(stream::Codec::Av1), "b"), (12, Content::Sound, "a")];
        let expected = expected.map(|(number, content, note)| state::Stream { number, content, note: note.into() });
        assert_eq!(streams(&state), expected);
    }

    #[test]
    fn a_client_may_move_to_another_thread() {
        fn sent<T: Send>() {}
        sent::<Client>();
    }
}
