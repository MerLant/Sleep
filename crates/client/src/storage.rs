use std::path::PathBuf;

use anyhow::Result;

use crate::settings::Settings;

/// What is kept until the next start. Tokens are asked for on the threads of the backend, as
/// a keychain may be slow.
pub trait Storage: Send + Sync + 'static {
    fn token(&self, server: &str) -> Option<String>;
    fn save_token(&self, server: &str, token: &str);
    fn forget_token(&self, server: &str);
    fn save_settings(&self, settings: &Settings);
    /// Where the plugin from this folder keeps files of its own.
    fn plugin_files(&self, folder: &str) -> Result<PathBuf>;
}

/// For programs that are given everything from outside. Nothing is remembered but the files
/// of plugins.
pub struct Fixed {
    pub token: String,
    /// Every plugin gets a folder in it.
    pub files: PathBuf,
}

impl Storage for Fixed {
    fn token(&self, _server: &str) -> Option<String> {
        Some(self.token.clone())
    }

    fn save_token(&self, _server: &str, _token: &str) {}

    fn forget_token(&self, _server: &str) {}

    fn save_settings(&self, _settings: &Settings) {}

    fn plugin_files(&self, folder: &str) -> Result<PathBuf> {
        Ok(self.files.join(folder))
    }
}
