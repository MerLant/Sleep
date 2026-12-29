//! User preferences (TOML) and the login token (system keychain).

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sleep_media_audio::{Active, Extension, GATE, Place, Track, Values, extensions};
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

/// An extension with its switch and parameters. Those of plugins that are
/// not loaded stay in the list, unseen, with their place and values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Slot {
    pub id: String,
    pub on: bool,
    #[serde(default)]
    pub values: Values,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub server: String,
    pub username: String,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub stream_quality: Quality,
    pub stream_fps: u32,
    /// Of the screens we watch, in percent.
    pub stream_volume: u32,
    /// Folders of the plugins the user allows to run.
    pub plugins: Vec<String>,
    /// From the microphone to the encoder, in this order.
    pub extensions: Vec<Slot>,
    /// From the channel to the speakers, for every voice.
    pub voices: Vec<Slot>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server: "http://localhost:8080".into(),
            username: String::new(),
            input_device: None,
            output_device: None,
            stream_quality: Quality::Hd,
            stream_fps: 60,
            stream_volume: 100,
            plugins: vec![],
            extensions: vec![],
            voices: vec![],
        }
    }
}

impl Settings {
    /// `SLEEP_PROFILE` keeps several accounts apart on one machine.
    fn profile() -> String {
        std::env::var("SLEEP_PROFILE").unwrap_or_else(|_| "default".into())
    }

    pub fn path() -> Result<PathBuf> {
        let dir = dirs::config_dir().context("no config directory")?;
        Ok(dir.join("sleep").join(format!("{}.toml", Self::profile())))
    }

    pub fn load() -> Self {
        let mut settings = Self::read();
        settings.complete_extensions();
        settings
    }

    pub fn slots(&self, track: Track) -> &[Slot] {
        match track {
            Track::Microphone => &self.extensions,
            Track::Voices => &self.voices,
        }
    }

    pub fn slots_mut(&mut self, track: Track) -> &mut Vec<Slot> {
        match track {
            Track::Microphone => &mut self.extensions,
            Track::Voices => &mut self.voices,
        }
    }

    /// Leaves every extension in its lists once, and adds those that are
    /// missing where they usually belong.
    pub fn complete_extensions(&mut self) {
        self.complete(Track::Microphone);
        self.complete(Track::Voices);
    }

    fn complete(&mut self, track: Track) {
        let mut slots: Vec<Slot> = vec![];
        for slot in std::mem::take(self.slots_mut(track)) {
            if slots.iter().all(|s| s.id != slot.id) {
                slots.push(slot);
            }
        }
        for extension in extensions().into_iter().filter(|e| e.fits(track)) {
            if slots.iter().all(|s| s.id != extension.id) {
                let gate = slots.iter().position(|s| s.id == GATE);
                let at = gate.filter(|_| extension.place == Place::BeforeGate).unwrap_or(slots.len());
                let on = extension.on_by_default == Some(track);
                slots.insert(at, Slot { id: extension.id.into(), on, values: Values::new() });
            }
        }
        *self.slots_mut(track) = slots;
    }

    /// The extension behind a slot of this track, if it is loaded and may run.
    pub fn usable(&self, track: Track, slot: &Slot) -> Option<&'static Extension> {
        let allowed = |folder: &str| self.plugins.iter().any(|p| p == folder);
        Extension::find(&slot.id).filter(|e| e.fits(track) && e.plugin.is_none_or(allowed))
    }

    /// The extensions to run, in order.
    pub fn active_extensions(&self, track: Track) -> Vec<Active> {
        let runs = |s: &&Slot| s.on && self.usable(track, s).is_some();
        self.slots(track).iter().filter(runs).map(|s| Active { id: s.id.clone(), values: s.values.clone() }).collect()
    }

    /// The extensions that run and take files from the user.
    pub fn with_files(&self) -> Vec<&'static Extension> {
        let on = self.extensions.iter().filter(|s| s.on);
        on.filter_map(|s| self.usable(Track::Microphone, s)).filter(|e| !e.file_types.is_empty()).collect()
    }

    /// On the wrong side of the gate: it would cut off a sound, or noise
    /// would be cleaned out of what is already mixed.
    pub fn misplaced(&self, track: Track, index: usize) -> bool {
        let slot = &self.slots(track)[index];
        let gate = self.slots(track).iter().position(|s| s.id == GATE && s.on);
        let (Some(extension), Some(gate), true) = (Extension::find(&slot.id), gate, slot.on) else { return false };
        match extension.place {
            Place::BeforeGate => index > gate,
            Place::AfterGate => index < gate,
            Place::Anywhere => false,
        }
    }

    pub fn is_on(&self, id: &str) -> bool {
        self.extensions.iter().any(|s| s.id == id && s.on)
    }

    fn read() -> Self {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Settings {
        let mut s: Settings = toml::from_str(text).unwrap();
        s.complete_extensions();
        s
    }

    fn ids(s: &Settings) -> Vec<&str> {
        s.extensions.iter().map(|s| s.id.as_str()).collect()
    }

    #[test]
    fn missing_nodes_join_a_list_where_they_belong() {
        assert_eq!(ids(&parse("")), ["rn_noise", "clarity", "gate"]);
        let s = parse("[[extensions]]\nid = \"loudness\"\non = true\n[[extensions]]\nid = \"gate\"\non = true");
        assert_eq!(ids(&s), ["loudness", "rn_noise", "clarity", "gate"]);
        // Its plugin is not loaded: the slot is kept, but does not run.
        assert!(s.is_on("loudness"));
        let active = s.active_extensions(Track::Microphone);
        assert_eq!(active.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["rn_noise", "gate"]);
    }

    #[test]
    fn a_wrong_side_of_the_gate_is_noticed() {
        let mut s = parse("");
        let misplaced = |s: &Settings| (0..3).filter(|i| s.misplaced(Track::Microphone, *i)).collect::<Vec<_>>();
        assert!(misplaced(&s).is_empty());
        s.extensions.reverse();
        // The clarity is off for the microphone.
        assert_eq!(misplaced(&s), [2]);
        s.extensions[0].on = false;
        assert!(misplaced(&s).is_empty());
    }

    #[test]
    fn voices_have_a_list_of_their_own() {
        // The gate cannot get there, not even by hand.
        let s = parse("[[voices]]\nid = \"gate\"\non = true\n[[voices]]\nid = \"clarity\"\non = false");
        assert_eq!(s.voices.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["rn_noise", "gate", "clarity"]);
        let active = |s: &Settings| s.active_extensions(Track::Voices).into_iter().map(|a| a.id).collect::<Vec<_>>();
        assert!(active(&s).is_empty());
        assert_eq!(active(&parse("")), ["clarity"]);
    }

    #[test]
    fn order_switches_and_values_survive_saving() {
        let mut s = parse("plugins = [\"gigaedge\"]");
        s.extensions.reverse();
        s.extensions[0].on = false;
        s.extensions[0].values.insert("volume".into(), 70.0);
        assert_eq!(parse(&toml::to_string_pretty(&s).unwrap()), s);
    }
}
