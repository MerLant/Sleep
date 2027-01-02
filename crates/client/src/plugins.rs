//! The plugins that are switched on: what they are told, and what they want. Everything but
//! drawing is done here; that is for the program, if it has a window.

use std::sync::Arc;

use sleep_media_audio::Extension;
use sleep_media_audio::graph::{MAX_EXITS, Port, Wire};
use sleep_plugin::ui::View;
use sleep_plugin::{Action, sound, state, stream};
use sleep_plugin_host::host::{Event, Host};
use sleep_plugin_host::loader::{Plugin, loaded};
use sleep_plugin_host::nodes;
use sleep_protocol::{ChannelId, ChannelKind, MAX_TRACKS, ServerEvent, Track, TrackSpec, User, UserId, VoiceState};

use crate::backend::{Order, Update};
use crate::client::Client;
use crate::codecs;
use crate::model::Model;

/// What the user looks at, which only the program knows. A program without a window has
/// nothing to say here.
#[derive(Debug, Clone, Default)]
pub struct Seen {
    pub topic: Option<ChannelId>,
    /// The plugin's folder, and the id of its page.
    pub page: Option<(&'static str, String)>,
    /// No page covers the stage.
    pub stage: bool,
    /// The nodes and wires.
    pub graph: bool,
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
        let (number, codec) = (t.name.parse().ok()?, codecs::for_plugin(t.codec)?);
        Some(state::Stream { number, codec, note: t.note.clone() })
    };
    let mut streams: Vec<_> = state.tracks.iter().filter_map(stream).collect();
    streams.sort_by_key(|s| s.number);
    streams
}

fn wire(wire: &Wire) -> state::Wire {
    let port = |port: &Port| state::Port { node: port.node.clone(), number: port.number };
    state::Wire { from: port(&wire.from), to: port(&wire.to) }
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
    /// Local players held by plugins: `(plugin_folder, id)`.
    playing: Vec<(&'static str, u64)>,
    graph_open: bool,
    /// What the server sends us for that.
    subscribed: Vec<(UserId, TrackSpec)>,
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

    /// Whether the others can ask for something of a plugin.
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
            self.subscribed.clear();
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
        self.stop_orphaned();
    }

    /// Besides those of the settings, this may be one that is part of the program and has no
    /// library. It stops like the others, when they change.
    pub fn start_plugin(&mut self, plugin: &'static Plugin) {
        match self.storage.plugin_files(&plugin.folder) {
            Ok(files) => {
                let host = Host::start(plugin, files, self.backend.on_plugin(&plugin.folder));
                self.plugins.running.push(Running { plugin, host });
            }
            Err(e) => self.backend.notice(format!("Плагин «{}» не запущен: {e}", plugin.folder)),
        }
    }

    /// Only the plugins have the buttons that stop them.
    fn stop_orphaned(&mut self) {
        let hosts: Vec<_> = self.plugins.hosts().map(|(folder, _)| folder).collect();
        self.stop_streaming(|s| !hosts.contains(&s.plugin));
        self.stop_receiving(|_, r| !hosts.contains(&r.plugin));
        for (_, id) in self.plugins.playing.extract_if(.., |(plugin, _)| !hosts.contains(plugin)) {
            self.backend.send(Order::StopPlay(id));
        }
    }

    fn stop_receiving(&mut self, which: impl Fn(&Model, &Receiving) -> bool) {
        for Receiving { user, stream, .. } in self.plugins.receiving.extract_if(.., |r| which(&self.model, r)) {
            self.backend.send(Order::Receive { user, name: stream.to_string(), sink: None });
        }
        self.subscribe();
    }

    /// They or we have left, or they have stopped, or have something else for those who watch.
    pub(crate) fn stop_obsolete_receiving(&mut self) {
        self.stop_receiving(|model, r| !can_receive(model, r.user, r.stream));
    }

    /// Only the selected pictures and their attached audio.
    fn subscribe(&mut self) {
        let all = self.plugins.receiving.iter().flat_map(|r| {
            let tracks = self.model.voice.get(&r.user).map(|v| &*v.tracks).unwrap_or_default();
            let name = r.stream.to_string();
            let picture = tracks.iter().find(|t| t.codec.is_video() && t.name == name);
            let wanted = move |t: &&TrackSpec| picture.is_some_and(|p| t.accompanies(p));
            tracks.iter().filter(wanted).map(|t| (r.user, t.clone()))
        });
        let mut seen = std::collections::HashSet::new();
        let all: Vec<_> = all.filter(|(user, t)| seen.insert((*user, t.name.clone()))).collect();
        if self.plugins.subscribed != all {
            let track = |(user_id, spec): &(UserId, TrackSpec)| Track { user_id: *user_id, name: spec.name.clone() };
            self.backend.send(Order::Subscribe(all.iter().map(track).collect()));
            self.plugins.subscribed = all;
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
                self.stop_orphaned();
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
            Action::Stream(stream::Action::Start { room, codec, note, audio, feed }) => {
                let number = self.plugins.streamed + 1;
                let codec = codecs::of_plugin(codec);
                let group = audio
                    .filter(|id| self.settings().usable(id).is_some_and(|e| e.plugin == plugin.folder))
                    .map(str::to_owned);
                let spec = TrackSpec { name: number.to_string(), codec, on_request: true, note, group };
                // The user may add exits at any time.
                let room_left = self.plugins.streaming.len() < MAX_TRACKS - MAX_EXITS;
                let fits = room_left && TrackSpec::all_valid(std::slice::from_ref(&spec));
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
                    self.subscribe();
                }
            }
            Action::Stream(stream::Action::Leave(id)) => {
                self.stop_receiving(|_, r| (r.plugin, r.id) == (&plugin.folder, id));
            }
        }
        None
    }

    fn sound_action(&mut self, plugin: &'static Plugin, action: sound::Action) {
        let own = |node: &str| Extension::find(node).is_some_and(|e| e.plugin == plugin.folder);
        match action {
            sound::Action::Offer(kinds) => {
                let create = move |kind, source| nodes::create(plugin, kind, source);
                if let Err(e) = sleep_media_audio::add_nodes(&plugin.folder, kinds, create) {
                    return self.backend.notice(format!("Узлы плагина «{}» не добавлены: {e}", plugin.folder));
                }
                let running = |e: &&Extension| self.plugins.host(e.plugin).is_some();
                let enabled: Vec<_> =
                    sleep_media_audio::extensions().into_iter().filter(running).map(|e| &**e).collect();
                self.change_sound(|graph| graph.install(&enabled));
            }
            sound::Action::Configure { node, param, value } => {
                if own(&node) {
                    let all = self.settings().sound.nodes.iter().filter(|s| s.kind() == node);
                    let all: Vec<_> = all.map(|s| s.id.clone()).collect();
                    all.iter().for_each(|id| self.set_value(id, &param, value));
                }
            }
            sound::Action::Watch(watcher) => self.backend.send(Order::Watch(watcher)),
            sound::Action::Play { note, sink } => {
                self.plugins.playing.push((&plugin.folder, sink.id()));
                self.backend.send(Order::Play { note, sink });
            }
            sound::Action::StopPlay(id) => {
                let before = self.plugins.playing.len();
                self.plugins.playing.retain(|p| *p != (&plugin.folder, id));
                if self.plugins.playing.len() != before {
                    self.backend.send(Order::StopPlay(id));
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
        if self.plugins.graph_open != seen.graph {
            self.plugins.graph_open = seen.graph;
            self.backend.send(Order::KeepAudio(seen.graph));
        }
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
        let graph = &self.settings().sound;
        for slot in &graph.nodes {
            let extension = self.settings().usable(slot.kind()).filter(|e| e.plugin == folder);
            let Some(extension) = extension else { continue };
            let ids = extension.params.iter().map(|p| p.id.to_owned());
            let values = ids.zip(extension.values(&slot.values)).collect();
            let ends = graph.after([&*slot.id]).into_iter().filter_map(|id| graph.slot(id)?.extension());
            let on = slot.on && ends.clone().any(|e| e.outputs.is_empty());
            nodes.push(state::Node { id: slot.kind().to_owned(), on, values });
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
            wires: self.settings().sound.wires.iter().map(wire).collect(),
            graph: seen.graph,
        }
    }
}
