use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use sleep_plugin_host::loader;
use sleep_plugin_host::viewer::Shown;
use sleep_protocol::UserId;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::backend::{Backend, Command, Screen, Update};
use crate::model::Model;
use crate::plugins::{Plugins, Seen};
use crate::settings::Settings;
use crate::storage::Storage;

/// Everything a program has of the client. What is done with it is up to the program.
pub struct Client {
    pub model: Model,
    /// To be [saved](Self::save_settings) after a change.
    pub settings: Settings,
    pub plugins: Plugins,
    pub(crate) backend: Backend,
    pub(crate) storage: Arc<dyn Storage>,
}

impl Client {
    /// Signs in if the storage has a token, and starts the plugins that are loaded and
    /// allowed by the settings.
    pub fn start(mut settings: Settings, storage: impl Storage) -> Result<(Self, UnboundedReceiver<Update>)> {
        settings.sound.complete();
        let storage: Arc<dyn Storage> = Arc::new(storage);
        let (backend, updates) = Backend::start(settings.clone(), storage.clone())?;
        let (model, plugins) = Default::default();
        let mut client = Self { model, settings, plugins, backend, storage };
        client.sync_plugins();
        Ok((client, updates))
    }

    pub fn send(&self, command: Command) {
        self.backend.send(command);
    }

    /// Has to see every update, in order. Returns what the program may want to react to:
    /// everything but what only concerns plugins and has been done.
    pub fn update(&mut self, update: Update) -> Option<Update> {
        self.model.update(&update);
        self.plugins.forget(&update);
        match update {
            Update::Plugin(folder, event) => self.plugin_event(folder, event),
            update => Some(update),
        }
    }

    /// For programs without a window: the next thing to react to. Tells the plugins what is
    /// going on before it waits.
    pub async fn next(&mut self, updates: &mut UnboundedReceiver<Update>) -> Option<Update> {
        loop {
            if updates.is_empty() {
                self.tell_plugins(&Seen::default());
            }
            let update = updates.recv().await?;
            if let Some(update) = self.update(update) {
                return Some(update);
            }
        }
    }

    /// Makes use of changed settings, without keeping them.
    pub fn apply_settings(&self) {
        self.send(Command::Configure(Box::new(self.settings.clone())));
    }

    pub fn save_settings(&self) {
        self.storage.save_settings(&self.settings);
        self.apply_settings();
    }

    /// Runs the plugin in this folder from now on. Only after the user has agreed: its code
    /// has all of our rights.
    pub fn switch_on(&mut self, directory: &Path) -> Result<(), String> {
        let folder = &loader::load(directory)?.folder;
        self.settings.plugins.retain(|p| p != folder);
        self.settings.plugins.push(folder.clone());
        self.save_settings();
        self.sync_plugins();
        Ok(())
    }

    /// Its nodes and its UI stop at once; the library stays in memory until exit.
    pub fn switch_off(&mut self, folder: &str) {
        self.settings.plugins.retain(|p| p != folder);
        self.save_settings();
        self.sync_plugins();
    }

    /// Passes on what a viewer of this user's screen reports. Pictures are left in
    /// `screen`.
    pub fn on_shown(&self, user: UserId, screen: Screen) -> impl FnMut(Shown) + Send + 'static {
        self.backend.on_shown(user, screen)
    }
}
