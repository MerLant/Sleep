use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use sleep_media_audio::graph::Graph;
use sleep_plugin_host::loader;
use sleep_plugin_host::viewer::{Shown, Viewer};
use sleep_protocol::{ChannelId, MAX_MESSAGE_CHARS, MessageBody, UserId};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::backend::{Backend, Command, Credentials, Event, Incoming, Order, Screen, Update};
use crate::model::Model;
use crate::plugins::{Plugins, Seen};
use crate::settings::{Heard, Settings};
use crate::storage::Storage;

/// The others show it for a little longer.
const TYPING_EVERY: Duration = Duration::from_secs(3);

struct Watching {
    user: UserId,
    /// The one that shows it.
    plugin: &'static str,
}

/// Everything a program has of the client. What is done with it is up to the program.
pub struct Client {
    pub model: Model,
    pub plugins: Plugins,
    /// Private, as every change has to go through [`change`](Self::change).
    settings: Settings,
    watching: Option<Watching>,
    /// When the others were last told that we type, and where.
    typed: Option<(ChannelId, Instant)>,
    pub(crate) backend: Backend,
    pub(crate) storage: Arc<dyn Storage>,
}

impl Client {
    /// Signs in if the storage has a token, and starts the plugins that are loaded and
    /// allowed by the settings.
    pub fn start(mut settings: Settings, storage: impl Storage) -> Result<(Self, UnboundedReceiver<Incoming>)> {
        settings.sound.complete();
        let storage: Arc<dyn Storage> = Arc::new(storage);
        let (backend, updates) = Backend::start(settings.server.clone(), settings.audible(), storage.clone())?;
        let (model, plugins) = Default::default();
        let mut client = Self { model, plugins, settings, watching: None, typed: None, backend, storage };
        client.sync_plugins();
        Ok((client, updates))
    }

    pub fn send(&self, command: Command) {
        self.backend.send(Order::Command(command));
    }

    /// Has to see everything that comes in, in order. Returns what the program may want to
    /// react to: nothing if it only concerned plugins and has been done.
    pub fn update(&mut self, incoming: Incoming) -> Option<Update> {
        let update = match incoming.0 {
            Event::Update(update) => update,
            Event::Plugin(folder, event) => return self.plugin_event(folder, event),
        };
        self.model.update(&update);
        self.plugins.forget(&update);
        match &update {
            Update::SignedOut(_) => (self.watching, self.typed) = (None, None),
            Update::Voice(_) => self.watching = None,
            Update::Server(_) => self.stop_obsolete_watching(),
            Update::WatchEnded { user, .. } => {
                // Of somebody we watched before.
                if self.watched().is_some_and(|now| now != *user) {
                    return None;
                }
                self.watching = None;
            }
            _ => {}
        }
        Some(update)
    }

    /// For programs without a window: the next thing to react to. Tells the plugins what is
    /// going on before it waits.
    pub async fn next(&mut self, updates: &mut UnboundedReceiver<Incoming>) -> Option<Update> {
        loop {
            if updates.is_empty() {
                self.tell_plugins(&Seen::default());
            }
            let incoming = updates.recv().await?;
            if let Some(update) = self.update(incoming) {
                return Some(update);
            }
        }
    }

    // ---- account and messages ----

    /// Remembers the server and the name for the next time, too.
    pub fn sign_in(&mut self, credentials: Credentials) {
        self.change(|s| {
            s.server.clone_from(&credentials.server);
            s.username.clone_from(&credentials.username);
        });
        self.backend.send(Order::SignIn(credentials));
    }

    /// The error is for the user: the message has not been sent.
    pub fn send_message(&mut self, channel: ChannelId, content: &str) -> Result<(), String> {
        let content = content.trim();
        if content.is_empty() {
            return Err("Сообщение пустое".into());
        }
        if !self.model.reachable {
            return Err("Нет связи с сервером, сообщение не отправлено".into());
        }
        if content.chars().count() > MAX_MESSAGE_CHARS {
            return Err(format!("Сообщение длиннее {MAX_MESSAGE_CHARS} символов"));
        }
        self.typed = None;
        self.backend.send(Order::SendMessage(channel, MessageBody { content: content.into() }));
        Ok(())
    }

    /// To be called whenever something is typed: the others are told only as often as needed.
    pub fn typing(&mut self, channel: ChannelId) {
        if self.typed.is_none_or(|(to, at)| to != channel || at.elapsed() > TYPING_EVERY) {
            self.typed = Some((channel, Instant::now()));
            self.backend.send(Order::Typing(channel));
        }
    }

    // ---- somebody's screen ----

    /// Passes on what a viewer of this user's screen reports. Pictures are left in
    /// `screen`.
    pub fn on_shown(&self, user: UserId, screen: Screen) -> impl FnMut(Shown) + Send + 'static {
        self.backend.on_shown(user, screen)
    }

    /// Shows the screen of somebody in our room, in place of the one before, until they stop
    /// sharing it, they or we leave, or the plugin is switched off.
    pub fn watch(&mut self, user: UserId, viewer: Viewer) {
        self.watching = Some(Watching { user, plugin: viewer.plugin() });
        self.backend.send(Order::Watch(Some((user, viewer))));
        self.stop_obsolete_watching();
    }

    pub fn stop_watching(&mut self) {
        if self.watching.take().is_some() {
            self.backend.send(Order::Watch(None));
        }
    }

    pub fn watched(&self) -> Option<UserId> {
        self.watching.as_ref().map(|w| w.user)
    }

    fn stop_obsolete_watching(&mut self) {
        let Some(user) = self.watched() else { return };
        if !self.model.voice.get(&user).is_some_and(|v| v.sharing && self.model.in_room(v.channel_id)) {
            self.end_watching(None);
        }
    }

    /// Not by the user, so the program has to be told.
    fn end_watching(&mut self, reason: Option<String>) {
        let Some(user) = self.watched() else { return };
        self.stop_watching();
        self.backend.update(Update::WatchEnded { user, reason });
    }

    // ---- settings ----

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The only way to change settings: they are stored and made use of.
    fn change<T>(&mut self, change: impl FnOnce(&mut Settings) -> T) -> T {
        let before = self.settings.clone();
        let result = change(&mut self.settings);
        if self.settings != before {
            self.storage.save_settings(&self.settings);
        }
        // Even if they are the same: plugins may have brought nodes that are in them.
        self.backend.send(Order::Sound(Box::new(self.settings.audible())));
        result
    }

    /// The nodes, and the wires between them.
    pub fn change_sound<T>(&mut self, change: impl FnOnce(&mut Graph) -> T) -> T {
        self.change(|s| change(&mut s.sound))
    }

    /// `None` is the one the system prefers.
    pub fn set_input_device(&mut self, name: Option<String>) {
        self.change(|s| s.input_device = name);
    }

    /// `None` is the one the system prefers.
    pub fn set_output_device(&mut self, name: Option<String>) {
        self.change(|s| s.output_device = name);
    }

    pub fn set_only_speech(&mut self, on: bool) {
        self.change(|s| s.only_speech = on);
    }

    /// In percent.
    pub fn set_volume(&mut self, user: UserId, heard: Heard, percent: u32) {
        self.change(|s| s.set_volume(user, heard, percent));
    }

    // ---- which plugins run ----

    /// Runs the plugin in this folder from now on. Only after the user has agreed: its code
    /// has all of our rights.
    pub fn switch_on(&mut self, directory: &Path) -> Result<(), String> {
        let folder = &loader::load(directory)?.folder;
        self.change(|s| {
            s.plugins.retain(|p| p != folder);
            s.plugins.push(folder.clone());
        });
        self.sync_plugins();
        Ok(())
    }

    /// For a new version that cannot be loaded before the next start, as the old one is in
    /// memory. Only after the user has agreed, too.
    pub fn switch_on_after_restart(&mut self, folder: &str) {
        self.change(|s| {
            if !s.plugins.iter().any(|p| p == folder) {
                s.plugins.push(folder.to_owned());
            }
        });
    }

    /// Its nodes, its UI and the screen it shows stop at once; the library stays in memory
    /// until exit.
    pub fn switch_off(&mut self, folder: &str) {
        self.change(|s| s.plugins.retain(|p| p != folder));
        if self.watching.as_ref().is_some_and(|w| w.plugin == folder) {
            self.end_watching(Some("видеоплагин выключен".into()));
        }
        self.sync_plugins();
    }
}
