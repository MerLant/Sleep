//! User preferences (TOML) and the login token (system keychain).

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

const SERVICE: &str = "sleep-desktop";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Hd,
    Qhd,
    Uhd,
}

impl Quality {
    pub const ALL: [Self; 3] = [Self::Hd, Self::Qhd, Self::Uhd];

    pub fn limits(self) -> (u32, u32) {
        match self {
            Self::Hd => (1920, 1080),
            Self::Qhd => (2560, 1440),
            Self::Uhd => (3840, 2160),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Hd => "1080p",
            Self::Qhd => "1440p",
            Self::Uhd => "4K",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub server: String,
    pub username: String,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub noise_suppression: bool,
    pub stream_quality: Quality,
    pub stream_fps: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server: "http://localhost:8080".into(),
            username: String::new(),
            input_device: None,
            output_device: None,
            noise_suppression: true,
            stream_quality: Quality::Hd,
            stream_fps: 60,
        }
    }
}

impl Settings {
    /// `SLEEP_PROFILE` keeps several accounts apart on one machine.
    fn profile() -> String {
        std::env::var("SLEEP_PROFILE").unwrap_or_else(|_| "default".into())
    }

    fn path() -> Result<PathBuf> {
        let dir = dirs::config_dir().context("no config directory")?;
        Ok(dir.join("sleep").join(format!("{}.toml", Self::profile())))
    }

    pub fn load() -> Self {
        let read = || -> Result<Self> { Ok(toml::from_str(&std::fs::read_to_string(Self::path()?)?)?) };
        match read() {
            Ok(s) => s,
            Err(e) => {
                if Self::path().is_ok_and(|p| p.exists()) {
                    warn!("ignoring unreadable settings: {e:#}");
                }
                Self::default()
            }
        }
    }

    pub fn save(&self) {
        let write = || -> Result<()> {
            let path = Self::path()?;
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            Ok(std::fs::write(path, toml::to_string_pretty(self)?)?)
        };
        if let Err(e) = write() {
            warn!("settings not saved: {e:#}");
        }
    }
}

fn entry(server: &str) -> Result<keyring::Entry> {
    Ok(keyring::Entry::new(SERVICE, &format!("{}@{server}", Settings::profile()))?)
}

/// `SLEEP_TOKEN` signs in without the keychain (headless machines, testing).
pub fn load_token(server: &str) -> Option<String> {
    if let Ok(token) = std::env::var("SLEEP_TOKEN") {
        return Some(token);
    }
    entry(server).and_then(|e| Ok(e.get_password()?)).ok()
}

pub fn save_token(server: &str, token: &str) {
    if let Err(e) = entry(server).and_then(|e| Ok(e.set_password(token)?)) {
        warn!("the login will not be remembered: {e:#}");
    }
}

pub fn forget_token(server: &str) {
    let _ = entry(server).and_then(|e| Ok(e.delete_credential()?));
}
