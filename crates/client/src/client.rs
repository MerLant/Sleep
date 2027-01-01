use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use sleep_media_audio::graph::Graph;
use sleep_plugin_host::loader;
use sleep_protocol::{ChannelId, MAX_MESSAGE_CHARS, MessageBody, UserId};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::backend::{Backend, Command, Credentials, Event, Incoming, Order, Update};
use crate::model::Model;
use crate::plugins::{Plugins, Seen};
use crate::settings::Settings;
use crate::storage::Storage;

/// The others show it for a little longer.
const TYPING_EVERY: Duration = Duration::from_secs(3);

/// Everything a program has of the client. What is done with it is up to the program.
pub struct Client {
    pub model: Model,
    pub plugins: Plugins,
    /// Private, as every change has to go through [`change`](Self::change).
    settings: Settings,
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
        let mut client = Self { model, plugins, settings, typed: None, backend, storage };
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
            Update::SignedOut(_) => self.typed = None,
            Update::Server(_) => self.stop_obsolete_receiving(),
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

    /// In percent, for what they send to everybody with this note. The voice has none.
    pub fn set_volume(&mut self, user: UserId, note: &str, percent: u32) {
        self.change(|s| s.set_volume(user, note, percent));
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

    /// Its nodes, its UI and its streams stop at once; the library stays in memory
    /// until exit.
    pub fn switch_off(&mut self, folder: &str) {
        self.change(|s| s.plugins.retain(|p| p != folder));
        self.sync_plugins();
    }
}
