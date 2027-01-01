//! What the user has chosen. Where it is kept is up to the program; it is changed only by
//! methods of [`Client`](crate::Client), which keep it and make use of it at once.

use serde::{Deserialize, Serialize};
use sleep_media_audio::Extension;
use sleep_media_audio::graph::Graph;
use sleep_protocol::UserId;

/// How loud something of a participant is, in percent. User ids mean something only together
/// with their server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Volumes {
    pub server: String,
    pub user: UserId,
    /// Of the track, as its number is another one every time. The voice has none.
    #[serde(default)]
    pub note: String,
    #[serde(alias = "voice")]
    pub percent: u32,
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
    /// What the backend needs of the settings: how everything sounds on the current server.
    /// The rest of it is up to the backend.
    pub fn audible(&self) -> sleep_media_audio::Settings {
        let here = self.volumes.iter().filter(|v| v.server == self.server);
        sleep_media_audio::Settings {
            input: self.input_device.clone(),
            output: self.output_device.clone(),
            graph: self.running(),
            only_speech: self.only_speech,
            gains: here.map(|v| ((v.user.0, v.note.clone()), Volumes::gain(v.percent))).collect(),
            ..Default::default()
        }
    }

    /// In percent.
    pub fn volume(&self, user: UserId, note: &str) -> u32 {
        let known = self.volumes.iter().find(|v| self.is_of(v, user, note));
        known.map_or(Volumes::NORMAL, |v| v.percent.min(Volumes::MAX))
    }

    pub(crate) fn set_volume(&mut self, user: UserId, note: &str, percent: u32) {
        let mut volumes = std::mem::take(&mut self.volumes);
        volumes.retain(|v| !self.is_of(v, user, note));
        let (server, note) = (self.server.clone(), note.to_owned());
        volumes.push(Volumes { server, user, note, percent: percent.min(Volumes::MAX) });
        self.volumes = volumes;
    }

    fn is_of(&self, volume: &Volumes, user: UserId, note: &str) -> bool {
        volume.server == self.server && volume.user == user && volume.note == note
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
}
