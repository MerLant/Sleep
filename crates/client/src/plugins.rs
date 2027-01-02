//! The plugins that are switched on: what they are told, and what they want. Everything but
//! drawing is done here; that is for the program, if it has a window.

use std::sync::Arc;

use sleep_i18n::tf;
use sleep_plugin::i18n::Catalog;
use sleep_plugin::events::Events;
use sleep_plugin::ui::View;
use sleep_plugin::{Action, ext, state, stream};
use sleep_plugin_host::host::{Event, Host};
use sleep_plugin_host::loader::{Plugin, loaded};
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
    confirm_leave: Option<String>,
}

/// Somebody's track that a plugin receives.
struct Receiving {
    plugin: &'static str,
    /// Of the stream.
    id: u64,
    user: UserId,
    track: String,
}

fn tracks_of(state: &VoiceState) -> Vec<state::Track> {
    state
        .tracks
        .iter()
        .map(|t| state::Track {
            name: t.name.clone(),
            codec: codecs::for_plugin(t.codec),
            on_request: t.on_request,
            group: t.group.clone(),
            note: t.note.clone(),
        })
        .collect()
}

/// Whether this user has this track in the room we are in.
fn can_receive(model: &Model, user: UserId, track: &str) -> bool {
    model.voice.get(&user).is_some_and(|v| v.tracks.iter().any(|t| t.name == track) && model.in_room(v.channel_id))
}

struct ProvidedExt {
    plugin: &'static str,
    id: u64,
    topic: &'static str,
    schema: [u8; 16],
    data: Arc<ext::Erased>,
}

struct ExtWatcher {
    plugin: &'static str,
    topic: &'static str,
    schema: [u8; 16],
    listener: Events<Vec<ext::Entry>>,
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
    /// What the server sends us for that.
    subscribed: Vec<(UserId, TrackSpec)>,
    /// Those of the open topic, as plugins get them.
    messages: Option<(ChannelId, Arc<[state::Message]>)>,
    /// Generic cross-plugin extensions.
    extensions: Vec<ProvidedExt>,
    ext_watchers: Vec<ExtWatcher>,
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

    /// Whether any plugin is currently publishing a track.
    pub fn streaming(&self) -> bool {
        !self.streaming.is_empty()
    }

    /// Confirmation message to show before switching rooms, if any published track requests one.
    pub fn confirm_leave(&self) -> Option<&str> {
        self.streaming.iter().find_map(|s| s.confirm_leave.as_deref())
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
            Err(e) => self.backend.notice(tf("plugins.start_failed", &[("name", &plugin.folder), ("error", &e)])),
        }
    }

    /// Only the plugins have the buttons that stop them.
    fn stop_orphaned(&mut self) {
        let hosts: Vec<_> = self.plugins.hosts().map(|(folder, _)| folder).collect();
        self.stop_streaming(|s| !hosts.contains(&s.plugin));
        self.stop_receiving(|_, r| !hosts.contains(&r.plugin));
        self.plugins.ext_watchers.retain(|w| hosts.contains(&w.plugin) && w.listener.is_heard());
        let removed: Vec<_> = self
            .plugins
            .extensions
            .extract_if(.., |e| !hosts.contains(&e.plugin))
            .map(|e| (e.topic, e.schema))
            .collect();
        for (topic, schema) in removed {
            self.notify_ext_watchers(topic, schema);
        }
    }

    fn notify_ext_watchers(&mut self, topic: &'static str, schema: [u8; 16]) {
        self.plugins.ext_watchers.retain(|w| w.listener.is_heard());
        let entries: Vec<_> = self
            .plugins
            .extensions
            .iter()
            .filter(|e| e.topic == topic && e.schema == schema)
            .map(|e| ext::Entry { plugin: e.plugin.to_owned(), data: e.data.clone() })
            .collect();
        for w in &self.plugins.ext_watchers {
            if w.topic == topic && w.schema == schema {
                w.listener.send(entries.clone());
            }
        }
    }

    fn stop_receiving(&mut self, which: impl Fn(&Model, &Receiving) -> bool) {
        for Receiving { user, track, .. } in self.plugins.receiving.extract_if(.., |r| which(&self.model, r)) {
            self.backend.send(Order::Receive { user, name: track, sink: None });
        }
        self.subscribe();
    }

    /// They or we have left, or they have stopped, or have something else for those who watch.
    pub(crate) fn stop_obsolete_receiving(&mut self) {
        self.stop_receiving(|model, r| !can_receive(model, r.user, &r.track));
    }

    /// Subscribes to all `on_request` tracks currently requested by plugins.
    fn subscribe(&mut self) {
        let mut seen = std::collections::HashSet::new();
        let all: Vec<_> = self
            .plugins
            .receiving
            .iter()
            .filter_map(|r| {
                let tracks = self.model.voice.get(&r.user).map(|v| &*v.tracks)?;
                let spec = tracks.iter().find(|t| t.on_request && t.name == r.track)?;
                seen.insert((r.user, spec.name.clone())).then(|| (r.user, spec.clone()))
            })
            .collect();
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
                self.backend.notice(tf("plugins.stopped", &[("name", &folder), ("error", &e)]));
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
            Action::Ext(action) => self.ext_action(plugin, action),
            Action::Stream(stream::Action::Publish { spec: publish, feed }) => {
                let name = if publish.name.is_empty() {
                    self.plugins.streamed += 1;
                    self.plugins.streamed.to_string()
                } else {
                    publish.name
                };
                let codec = codecs::of_plugin(publish.codec);
                let spec = TrackSpec {
                    name,
                    codec,
                    on_request: publish.on_request,
                    note: publish.note,
                    group: publish.group,
                };
                let duplicate = self.plugins.streaming.iter().any(|s| s.spec.name == spec.name);
                let room_left = self.plugins.streaming.len() < MAX_TRACKS;
                let fits = !duplicate && room_left && TrackSpec::all_valid(std::slice::from_ref(&spec));
                // The room it was meant for. Otherwise it ends here, as `feed` is dropped.
                if fits && self.model.room.is_some_and(|r| r.connected && r.channel.0 == publish.room) {
                    self.plugins.streaming.push(Streaming {
                        plugin: &plugin.folder,
                        id: feed.id(),
                        spec: spec.clone(),
                        confirm_leave: publish.confirm_leave,
                    });
                    self.backend.send(Order::Stream { spec, feed: Some(feed) });
                }
            }
            Action::Stream(stream::Action::End(id)) => {
                self.stop_streaming(|s| (s.plugin, s.id) == (&plugin.folder, id));
            }
            Action::Stream(stream::Action::Receive { user, track, sink }) => {
                // Otherwise it ends here, as `sink` is dropped.
                let user = UserId(user);
                if self.model.room.is_some_and(|r| r.connected) && can_receive(&self.model, user, &track) {
                    let receiving = &mut self.plugins.receiving;
                    receiving.retain(|r| (r.user, r.track.as_str()) != (user, track.as_str()));
                    receiving.push(Receiving { plugin: &plugin.folder, id: sink.id(), user, track: track.clone() });
                    self.backend.send(Order::Receive { user, name: track, sink: Some(sink) });
                    self.subscribe();
                }
            }
            Action::Stream(stream::Action::Leave(id)) => {
                self.stop_receiving(|_, r| (r.plugin, r.id) == (&plugin.folder, id));
            }
            Action::Stream(stream::Action::Speaking { user, speaking }) => {
                if let Some(user) = user.map(UserId).or(self.model.me) {
                    self.backend.send(Order::Speaking { user, speaking });
                }
            }
        }
        None
    }

    fn ext_action(&mut self, plugin: &'static Plugin, action: ext::Action) {
        match action {
            ext::Action::Provide { id, topic, schema, data } => {
                self.plugins.extensions.push(ProvidedExt { plugin: &plugin.folder, id, topic, schema, data });
                self.notify_ext_watchers(topic, schema);
            }
            ext::Action::Withdraw(id) => {
                let removed: Vec<_> = self
                    .plugins
                    .extensions
                    .extract_if(.., |e| (e.plugin, e.id) == (&plugin.folder, id))
                    .map(|e| (e.topic, e.schema))
                    .collect();
                for (topic, schema) in removed {
                    self.notify_ext_watchers(topic, schema);
                }
            }
            ext::Action::Watch { topic, schema, listener } => {
                let entries: Vec<_> = self
                    .plugins
                    .extensions
                    .iter()
                    .filter(|e| e.topic == topic && e.schema == schema)
                    .map(|e| ext::Entry { plugin: e.plugin.to_owned(), data: e.data.clone() })
                    .collect();
                listener.send(entries);
                self.plugins.ext_watchers.push(ExtWatcher { plugin: &plugin.folder, topic, schema, listener });
            }
        }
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
            host.tell(state::State { page, streaming, ..everything.clone() });
        }
        self.plugins.running = all;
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
        let locale = sleep_i18n::locale();
        let catalog = Catalog(sleep_i18n::snapshot());
        let Some(me) = self.model.me else { return state::State { locale, catalog, ..state::State::default() } };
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
                tracks: tracks_of(v),
            }),
        };
        state::State {
            locale,
            catalog,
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
            receiving: self.plugins.receiving.iter().map(|r| (r.user.0, r.track.clone())).collect(),
            stage: seen.stage,
            page: None,
            streaming: false,
        }
    }
}
