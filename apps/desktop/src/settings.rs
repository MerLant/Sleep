//! User preferences (TOML) and the login token (system keychain).

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sleep_media_audio::graph::{self, Graph};
use sleep_media_audio::{Extension, Gains};
use sleep_protocol::UserId;
use tracing::warn;

const SERVICE: &str = "sleep-desktop";

/// What we hear of a participant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Heard {
    Voice,
    /// Clips they play. Of ourselves, those we play and hear.
    Sounds,
    /// The sound of their screen.
    Screen,
}

/// How loud a participant is, in percent. User ids mean something only together
/// with their server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Volumes {
    pub server: String,
    pub user: UserId,
    pub voice: u32,
    pub sounds: u32,
    pub screen: u32,
}

impl Volumes {
    pub const NORMAL: u32 = 100;
    pub const MAX: u32 = 200;

    /// Squared: closer to how loudness is perceived. 200 % are 12 dB.
    fn gain(percent: u32) -> f32 {
        (percent.min(Self::MAX) as f32 / Self::NORMAL as f32).powi(2)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub server: String,
    pub username: String,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    /// Folders of the plugins the user allows to run.
    pub plugins: Vec<String>,
    /// The voice is sent while the user speaks. Otherwise always.
    pub only_speech: bool,
    /// What happens to all sound.
    pub sound: Graph,
    /// Of those whose volume has been changed.
    pub volumes: Vec<Volumes>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server: "http://localhost:8080".into(),
            username: String::new(),
            input_device: None,
            output_device: None,
            plugins: vec![],
            only_speech: true,
            sound: Graph::default(),
            volumes: vec![],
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

    /// In percent.
    pub fn volume(&self, user: UserId, heard: Heard) -> u32 {
        let known = self.volumes.iter().find(|v| v.user == user && v.server == self.server);
        known
            .map_or(Volumes::NORMAL, |v| match heard {
                Heard::Voice => v.voice,
                Heard::Sounds => v.sounds,
                Heard::Screen => v.screen,
            })
            .min(Volumes::MAX)
    }

    pub fn set_volume(&mut self, user: UserId, heard: Heard, percent: u32) {
        let known = self.volumes.iter().position(|v| v.user == user && v.server == self.server);
        let at = known.unwrap_or_else(|| {
            let [voice, sounds, screen] = [Volumes::NORMAL; 3];
            self.volumes.push(Volumes { server: self.server.clone(), user, voice, sounds, screen });
            self.volumes.len() - 1
        });
        let volume = &mut self.volumes[at];
        let percent = percent.min(Volumes::MAX);
        match heard {
            Heard::Voice => volume.voice = percent,
            Heard::Sounds => volume.sounds = percent,
            Heard::Screen => volume.screen = percent,
        }
    }

    pub fn gain(&self, user: UserId, heard: Heard) -> f32 {
        Volumes::gain(self.volume(user, heard))
    }

    /// For everyone on this server whose volume has been changed.
    pub fn gains(&self) -> HashMap<i64, Gains> {
        let here = self.volumes.iter().filter(|v| v.server == self.server);
        here.map(|v| (v.user.0, Gains { voice: Volumes::gain(v.voice), sounds: Volumes::gain(v.sounds) })).collect()
    }

    /// The extension with this id, if its plugin is loaded and may run.
    pub fn usable(&self, kind: &str) -> Option<&'static Extension> {
        let allowed = |folder: &str| self.plugins.iter().any(|p| p == folder);
        Extension::find(kind).filter(|e| e.plugin.is_none_or(allowed))
    }

    /// What the engine runs: nodes of plugins that are not allowed are off.
    pub fn running(&self) -> Graph {
        let mut graph = self.sound.clone();
        for slot in &mut graph.nodes {
            slot.on &= self.usable(slot.kind()).is_some();
        }
        graph
    }

    /// Whether a node runs that plays something to the others.
    pub fn plays_sounds(&self) -> bool {
        self.sound.nodes.iter().any(|s| {
            s.on && self.usable(s.kind()).is_some_and(|e| e.inputs.is_empty())
                && [graph::VOICE, graph::SOUNDS].iter().any(|end| self.sound.reaches(&s.id, end))
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use sleep_media_audio::graph::Wire;

    fn parse(text: &str) -> Settings {
        let mut s: Settings = toml::from_str(text).unwrap();
        s.sound.complete();
        s
    }

    /// The kinds of the nodes on the way from one to the other.
    fn row<'a>(s: &'a Settings, from: &str, to: &str) -> Vec<&'a str> {
        let next = |at: &str| s.sound.wires.iter().find(|w| w.from.node == at).map(|w| w.to.node.as_str());
        let nodes = std::iter::successors(next(from), |at| next(at)).take_while(|at| *at != to);
        nodes.map(|id| s.sound.slot(id).unwrap().kind()).collect()
    }

    fn rows(s: &Settings) -> [Vec<&str>; 2] {
        [row(s, graph::MICROPHONE, graph::VOICE), row(s, graph::PEOPLE, graph::SPEAKERS)]
    }

    #[test]
    fn new_users_get_the_usual_nodes() {
        let s = parse("");
        assert_eq!(rows(&s), [["rn_noise"], ["clarity"]]);
        assert!(s.only_speech && !s.plays_sounds());
    }

    #[test]
    fn a_plugin_that_is_not_allowed_does_not_run() {
        let s =
            parse("[sound]\nwires = [\"in:0 > pad:0\", \"pad:0 > out:0\"]\n[[sound.nodes]]\nid = \"pad\"\non = true");
        assert!(s.sound.slot("pad").unwrap().on);
        assert!(!s.running().slot("pad").unwrap().on);
        assert_eq!(row(&s, graph::MICROPHONE, graph::VOICE), ["pad"]);
    }

    #[test]
    fn volumes_belong_to_a_person_on_a_server() {
        let mut s = parse("server = \"a\"");
        let (one, two) = (UserId(1), UserId(2));
        s.set_volume(one, Heard::Voice, 50);
        s.set_volume(one, Heard::Sounds, 0);
        s.set_volume(two, Heard::Screen, 900);
        let mut s = parse(&toml::to_string_pretty(&s).unwrap());
        let volumes =
            |s: &Settings, user| [Heard::Voice, Heard::Sounds, Heard::Screen].map(|heard| s.volume(user, heard));
        assert_eq!((volumes(&s, one), volumes(&s, two)), ([50, 0, 100], [100, 100, 200]));
        assert_eq!(s.gains()[&1], Gains { voice: 0.25, sounds: 0.0 });
        assert_eq!((s.gains()[&2], s.gain(two, Heard::Screen)), (Gains::default(), 4.0));
        // Somebody else has the same number there.
        s.server = "b".into();
        assert_eq!(volumes(&s, one), [100; 3]);
        assert!(s.gains().is_empty());
    }

    #[test]
    fn wires_and_values_survive_saving() {
        let mut s = parse("plugins = [\"gigaedge\"]");
        let another = s.sound.add("clarity");
        let first = s.sound.wires.iter().find(|w| w.from.node == graph::MICROPHONE).unwrap().clone();
        s.sound.put_into(&another, &first);
        s.sound.remove("rn_noise");
        s.sound.nodes[0].values.insert("volume".into(), 70.0);
        s.sound.disconnect(&Wire::between(graph::PEOPLE_SOUNDS, graph::SPEAKERS));
        s.only_speech = false;
        assert_eq!(parse(&toml::to_string_pretty(&s).unwrap()), s);
    }
}
