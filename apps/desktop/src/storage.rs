//! Keeps user preferences (TOML), the login token (system keychain) and files of plugins.

use std::path::PathBuf;

use anyhow::{Context, Result};
use sleep_client::Storage;
use sleep_client::settings::Settings;
use tracing::warn;

use crate::plugins;

const SERVICE: &str = "sleep-desktop";

/// `SLEEP_PROFILE` keeps several accounts apart on one machine.
fn profile() -> String {
    std::env::var("SLEEP_PROFILE").unwrap_or_else(|_| "default".into())
}

fn path() -> Result<PathBuf> {
    let dir = dirs::config_dir().context("no config directory")?;
    Ok(dir.join("sleep").join(format!("{}.toml", profile())))
}

pub fn load() -> Settings {
    let read = || -> Result<Settings> { Ok(toml::from_str(&std::fs::read_to_string(path()?)?)?) };
    match read() {
        Ok(s) => s,
        Err(e) => {
            if path().is_ok_and(|p| p.exists()) {
                warn!("ignoring unreadable settings: {e:#}");
            }
            plugins::defaults()
        }
    }
}

fn save(settings: &Settings) {
    let write = || -> Result<()> {
        let path = path()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Ok(std::fs::write(path, toml::to_string_pretty(settings)?)?)
    };
    if let Err(e) = write() {
        warn!("settings not saved: {e:#}");
    }
}

fn entry(server: &str) -> Result<keyring::Entry> {
    Ok(keyring::Entry::new(SERVICE, &format!("{}@{server}", profile()))?)
}

pub struct Disk;

impl Storage for Disk {
    /// `SLEEP_TOKEN` signs in without the keychain (headless machines, testing).
    fn token(&self, server: &str) -> Option<String> {
        if let Ok(token) = std::env::var("SLEEP_TOKEN") {
            return Some(token);
        }
        entry(server).and_then(|e| Ok(e.get_password()?)).ok()
    }

    fn save_token(&self, server: &str, token: &str) {
        if let Err(e) = entry(server).and_then(|e| Ok(e.set_password(token)?)) {
            warn!("the login will not be remembered: {e:#}");
        }
    }

    fn forget_token(&self, server: &str) {
        let _ = entry(server).and_then(|e| Ok(e.delete_credential()?));
    }

    fn save_settings(&self, settings: &Settings) {
        save(settings);
    }

    fn plugin_files(&self, folder: &str) -> Result<PathBuf> {
        plugins::files(folder)
    }
}
