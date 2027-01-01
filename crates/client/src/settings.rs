//! What the user has chosen. Where it is kept is up to the program; it is changed only by
//! methods of [`Client`](crate::Client), which keep it and make use of it at once.

use serde::{Deserialize, Serialize};
use sleep_media_audio::graph::{self, Graph};
use sleep_media_audio::{Extension, Gains};
use sleep_protocol::UserId;

/// What we hear of a participant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Heard {
    Voice,
    /// What they play beside their voice. Of ourselves, those we play and hear.
    Sounds,
}

/// How loud a participant is, in percent. User ids mean something only together
/// with their server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Volumes {
    pub server: String,
    pub user: UserId,
    pub voice: u32,
    pub sounds: u32,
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
        let gains = |v: &Volumes| Gains { voice: Volumes::gain(v.voice), sounds: Volumes::gain(v.sounds) };
        sleep_media_audio::Settings {
            input: self.input_device.clone(),
            output: self.output_device.clone(),
            graph: self.running(),
            only_speech: self.only_speech,
            gains: here.map(|v| (v.user.0, gains(v))).collect(),
            ..Default::default()
        }
    }

    /// In percent.
    pub fn volume(&self, user: UserId, heard: Heard) -> u32 {
        let known = self.volumes.iter().find(|v| v.user == user && v.server == self.server);
        known
            .map_or(Volumes::NORMAL, |v| match heard {
                Heard::Voice => v.voice,
                Heard::Sounds => v.sounds,
            })
            .min(Volumes::MAX)
    }

    pub(crate) fn set_volume(&mut self, user: UserId, heard: Heard, percent: u32) {
        let known = self.volumes.iter().position(|v| v.user == user && v.server == self.server);
        let at = known.unwrap_or_else(|| {
            let [voice, sounds] = [Volumes::NORMAL; 2];
            self.volumes.push(Volumes { server: self.server.clone(), user, voice, sounds });
            self.volumes.len() - 1
        });
        let volume = &mut self.volumes[at];
        let percent = percent.min(Volumes::MAX);
        match heard {
            Heard::Voice => volume.voice = percent,
            Heard::Sounds => volume.sounds = percent,
        }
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
}
